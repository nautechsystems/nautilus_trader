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

use std::collections::VecDeque;

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use indexmap::IndexMap;
use jiff::Timestamp;
use nautilus_common::messages::data::{
    BarsResponse, BookDeltasResponse, BookDepthResponse, CustomDataResponse, DataRequestFailed,
    DataResponse, DataResponseEnvelope, FundingRatesResponse, InstrumentResponse,
    InstrumentsResponse, QuotesResponse, RequestBars, RequestBookDeltas, RequestBookDepth,
    RequestCommand, RequestCustomData, RequestFundingRates, RequestInstrument, RequestInstruments,
    RequestQuotes, RequestTrades, SubscribeBars, SubscribeCommand, SubscribeCustomData,
    SubscribeQuotes, SubscribeTrades, TradesResponse,
};
use nautilus_core::{
    Params, UUID4, UnixNanos,
    correctness::{FAILED, check_key_not_in_map},
};
use nautilus_model::{
    data::{
        Bar, BarType, BatchView, CustomData, DataBatch, FromDataBatch, FundingRateUpdate,
        NautilusDataType, OrderBookDelta, OrderBookDepth, QuoteTick, TradeTick,
    },
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
};
use nautilus_persistence::catalog::{
    traits::{CatalogInstrumentQuery, CatalogQuery, DataCatalog},
    worker::{CatalogReadTimeout, CatalogWorker},
};
use serde_json::Value;
use ustr::Ustr;

use super::{DataEngine, requests::request_params};

const PARAM_SKIP_CATALOG_DATA: &str = "skip_catalog_data";
pub(super) const PARAM_UPDATE_CATALOG: &str = "update_catalog";
const PARAM_FORCE_INSTRUMENT_UPDATE: &str = "force_instrument_update";
const PARAM_SUBSCRIPTION_NAME: &str = "subscription_name";
pub(super) const PARAM_FROM_DAY_START: &str = "from_day_start";
const CATALOG_CLIENT_ID: &str = "CATALOG";

pub(crate) type CatalogMap = AHashMap<Ustr, DataCatalog>;

impl DataEngine {
    /// Registers the `catalog` with the engine with an optional specific `name`.
    ///
    /// # Panics
    ///
    /// Panics if a catalog with the same `name` has already been registered.
    pub fn register_catalog(&mut self, catalog: DataCatalog, name: Option<&str>) {
        let name = Ustr::from(name.unwrap_or("catalog_0"));

        check_key_not_in_map(&name, &self.catalogs, "name", "catalogs").expect(FAILED);

        self.catalogs.insert(name, catalog);
        log::info!("Registered catalog <{name}>");
    }

    pub(super) fn subscribe_command_with_prefilled_start_ns(
        &mut self,
        cmd: SubscribeCommand,
    ) -> anyhow::Result<SubscribeCommand> {
        match cmd {
            SubscribeCommand::Quotes(cmd)
                if cmd.instrument_ids.len() == 1
                    && Self::is_start_ns_missing(cmd.params.as_ref()) =>
            {
                let identifier = cmd.instrument_ids[0].to_string();
                let params = self.params_with_prefilled_start_ns(
                    cmd.params.as_ref(),
                    &NautilusDataType::QuoteTick,
                    &identifier,
                )?;
                Ok(SubscribeCommand::Quotes(SubscribeQuotes { params, ..cmd }))
            }
            SubscribeCommand::Trades(cmd)
                if cmd.instrument_ids.len() == 1
                    && Self::is_start_ns_missing(cmd.params.as_ref()) =>
            {
                let identifier = cmd.instrument_ids[0].to_string();
                let params = self.params_with_prefilled_start_ns(
                    cmd.params.as_ref(),
                    &NautilusDataType::TradeTick,
                    &identifier,
                )?;
                Ok(SubscribeCommand::Trades(SubscribeTrades { params, ..cmd }))
            }
            SubscribeCommand::Bars(cmd)
                if cmd.bar_types.len() == 1
                    && cmd.single_bar_type()?.is_externally_aggregated()
                    && Self::is_start_ns_missing(cmd.params.as_ref()) =>
            {
                let identifier = cmd.single_bar_type()?.to_string();
                let params = self.params_with_prefilled_start_ns(
                    cmd.params.as_ref(),
                    &NautilusDataType::Bar,
                    &identifier,
                )?;
                Ok(SubscribeCommand::Bars(SubscribeBars { params, ..cmd }))
            }
            SubscribeCommand::Data(cmd) if Self::is_start_ns_missing(cmd.params.as_ref()) => {
                let type_name = cmd.data_type.type_name().to_string();
                let identifier = cmd.data_type.identifier().map(String::from);
                let params = self.params_with_custom_data_prefilled_start_ns(
                    cmd.params.as_ref(),
                    &type_name,
                    identifier.as_deref(),
                )?;
                Ok(SubscribeCommand::Data(SubscribeCustomData {
                    params,
                    ..cmd
                }))
            }
            _ => Ok(cmd),
        }
    }

    fn is_start_ns_missing(params: Option<&Params>) -> bool {
        params.is_none_or(|params| !params.contains_key("start_ns"))
    }

    fn params_with_prefilled_start_ns(
        &mut self,
        params: Option<&Params>,
        data_type: &NautilusDataType,
        identifier: &str,
    ) -> anyhow::Result<Option<Params>> {
        let last_timestamp = self.catalog_last_timestamp(data_type, identifier)?;

        Ok(Some(Self::params_with_start_ns(params, last_timestamp)))
    }

    fn params_with_custom_data_prefilled_start_ns(
        &mut self,
        params: Option<&Params>,
        type_name: &str,
        identifier: Option<&str>,
    ) -> anyhow::Result<Option<Params>> {
        let last_timestamp = self.catalog_custom_data_last_timestamp(type_name, identifier)?;

        Ok(Some(Self::params_with_start_ns(params, last_timestamp)))
    }

    fn params_with_start_ns(params: Option<&Params>, last_timestamp: Option<u64>) -> Params {
        let start_ns = last_timestamp.map_or(Value::Null, |last_timestamp| {
            Value::from(last_timestamp.saturating_add(1))
        });

        let mut params = params.map_or_default(|params| IndexMap::clone(params));

        params.insert("start_ns".to_string(), start_ns);

        Params::new(params)
    }

    fn catalog_last_timestamp(
        &mut self,
        data_type: &NautilusDataType,
        identifier: &str,
    ) -> anyhow::Result<Option<u64>> {
        for catalog in self.catalogs.values_mut() {
            if let Some(last_timestamp) =
                catalog.query_last_timestamp(data_type.clone(), Some(identifier))?
            {
                return Ok(Some(last_timestamp));
            }
        }

        Ok(None)
    }

    fn catalog_custom_data_last_timestamp(
        &mut self,
        type_name: &str,
        identifier: Option<&str>,
    ) -> anyhow::Result<Option<u64>> {
        // `make_path_custom_data` / `get_directory_intervals` are inherent on
        // `ParquetDataCatalog` and not exposed through `Catalog`. Use the
        // trait-level `query_last_timestamp` with `NautilusDataType::Custom` so the
        // path works for any backend that implements the trait.
        let data_type = NautilusDataType::Custom {
            type_name: type_name.to_string(),
        };

        for catalog in self.catalogs.values_mut() {
            if let Some(last_timestamp) =
                catalog.query_last_timestamp(data_type.clone(), identifier)?
            {
                return Ok(Some(last_timestamp));
            }
        }

        Ok(None)
    }

    /// Rejects a request asking for catalog write-back (`update_catalog`) that cannot get one:
    /// no catalog is registered, or the request carries a source schema or a record limit.
    pub(super) fn validate_catalog_update(&self, request: &RequestCommand) -> anyhow::Result<()> {
        if request_params(request).and_then(|p| p.get_bool(PARAM_UPDATE_CATALOG)) != Some(true) {
            return Ok(());
        }

        anyhow::ensure!(
            !self.catalogs.is_empty(),
            "Catalog write-back requires a registered catalog"
        );
        anyhow::ensure!(
            !request_has_schema(request),
            "Catalog write-back is unsupported for requests with a source schema"
        );
        anyhow::ensure!(
            request_limit(request).is_none(),
            "Catalog write-back is unsupported for requests with a record limit"
        );
        Ok(())
    }

    /// Writes `response` back to a catalog when `request` asks for it (`update_catalog`).
    /// `validate_catalog_update` has accepted the request.
    ///
    /// # Errors
    ///
    /// Returns an error if the requested write-back fails, so the response data is not
    /// persisted: an identifier's coverage is unverified, or a write fails.
    pub(super) fn update_catalog_from_response(
        &mut self,
        response: &DataResponse,
        request: &RequestCommand,
    ) -> anyhow::Result<()> {
        let Some(params) =
            request_params(request).filter(|p| p.get_bool(PARAM_UPDATE_CATALOG).unwrap_or(false))
        else {
            return Ok(());
        };

        if response
            .params()
            .is_some_and(|p| p.get_bool(PARAM_UPDATE_CATALOG) == Some(false))
        {
            return Ok(());
        }

        if let DataResponse::Instrument(value) = response {
            return self.write_response_instruments(std::slice::from_ref(&value.data), params);
        }

        if let DataResponse::Instruments(value) = response {
            return self.write_response_instruments(&value.data, params);
        }

        let batches = match response_batches(response) {
            Ok(batches) => batches,
            Err(e) => {
                log::error!("Cannot prepare response catalog write: {e}");
                anyhow::bail!(
                    "Catalog write-back failed: cannot prepare the response batches: {e}"
                );
            }
        };

        let bounds = response_write_bounds(request, response);
        let data_type = response.data_kind();
        let mut failures = Vec::new();

        for (identifier, batch) in batches {
            if !request_contains_batch(request, identifier.as_deref(), &batch) {
                log::warn!(
                    "Skipping catalog write-back because identifier coverage is unverified, request={}, identifier={identifier:?}",
                    request.request_id()
                );
                failures.push(format!(
                    "Catalog write-back failed: identifier coverage is unverified, identifier={identifier:?}"
                ));
                continue;
            }

            if let Err(e) =
                self.write_response_batch(&batch, &data_type, identifier.as_deref(), params, bounds)
            {
                log::error!("Catalog write-back failed for {identifier:?}: {e}");
                failures.push(format!("Catalog write-back failed for {identifier:?}: {e}"));
            }
        }

        if !failures.is_empty() {
            anyhow::bail!(failures.join("; "));
        }
        Ok(())
    }

    fn write_response_batch(
        &mut self,
        batch: &DataBatch,
        data_type: &NautilusDataType,
        identifier: Option<&str>,
        params: &Params,
        bounds: (Option<UnixNanos>, Option<UnixNanos>),
    ) -> anyhow::Result<()> {
        let name = self.catalog_for_update(data_type, identifier, params)?;
        let catalog = self
            .catalogs
            .get_mut(&name)
            .expect("selected catalog is registered");
        let (start, end) = bounds;
        if batch.is_empty() {
            if let (Some(start), Some(end)) = (start, end) {
                catalog.record_empty_coverage(data_type.clone(), identifier, start, end)?;
            }

            return Ok(());
        }

        catalog.write_data_batch(batch, start, end, Some(params.clone()))
    }

    fn write_response_instruments(
        &mut self,
        instruments: &[InstrumentAny],
        params: &Params,
    ) -> anyhow::Result<()> {
        let force = params
            .get_bool(PARAM_FORCE_INSTRUMENT_UPDATE)
            .unwrap_or(false);
        let mut failures = Vec::new();

        for instrument in instruments {
            let identifier = instrument.id().to_string();

            let result = (|| {
                let name = self.catalog_for_update(
                    &NautilusDataType::Instrument,
                    Some(&identifier),
                    params,
                )?;
                let catalog = self
                    .catalogs
                    .get_mut(&name)
                    .expect("selected catalog is registered");

                if !force {
                    let query = CatalogInstrumentQuery::new()
                        .with_instrument_ids(Some(vec![identifier.clone()]));

                    if !catalog.instruments(&query)?.is_empty() {
                        return Ok(());
                    }
                }

                catalog.write_instruments(std::slice::from_ref(instrument))
            })();

            if let Err(e) = result {
                log::error!("Instrument catalog write-back failed for {identifier}: {e}");
                failures.push(format!(
                    "Catalog write-back failed for instrument {identifier}: {e}"
                ));
            }
        }

        if !failures.is_empty() {
            anyhow::bail!(failures.join("; "));
        }
        Ok(())
    }

    fn catalog_for_update(
        &mut self,
        data_type: &NautilusDataType,
        identifier: Option<&str>,
        params: &Params,
    ) -> anyhow::Result<Ustr> {
        if let Some(name) = params.get_str("catalog_name").map(Ustr::from) {
            anyhow::ensure!(
                self.catalogs.contains_key(&name),
                "Catalog '{name}' is not registered"
            );
            return Ok(name);
        }

        let mut names: Vec<_> = self.catalogs.keys().copied().collect();
        names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        for name in &names {
            let catalog = self.catalogs.get_mut(name).expect("catalog key exists");
            if catalog
                .query_last_timestamp(data_type.clone(), identifier)?
                .is_some()
            {
                return Ok(*name);
            }
        }

        names
            .first()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("No catalog registered"))
    }

    pub(super) fn catalogs_registered(&self) -> bool {
        !self.catalogs.is_empty()
    }

    // Bounds the request window, checks coverage when catalog reads are enabled,
    // and plans one client leg per missing interval and an optional catalog leg.
    // With no catalog match and no resolvable client, the engine emits an empty
    // response keyed by the parent request ID.
    pub(super) fn dispatch_date_range_request(
        &mut self,
        req: RequestCommand,
    ) -> anyhow::Result<()> {
        if request_has_schema(&req) {
            return self.dispatch_request_to_client(req).map(|_| ());
        }

        if matches!(
            req,
            RequestCommand::Instrument(_) | RequestCommand::Instruments(_)
        ) {
            return self.dispatch_instrument_catalog_request(req);
        }

        if matches!(&req, RequestCommand::Quotes(r) if r.instrument_ids.len() > 1)
            || matches!(&req, RequestCommand::Trades(r) if r.instrument_ids.len() > 1)
        {
            return self.dispatch_batch_catalog_request(req);
        }

        let Some(key) = request_identifier(&req) else {
            return self.dispatch_request_to_client(req).map(|_| ());
        };

        let now_ns = self.clock.borrow().timestamp_ns();
        let now_dt = now_ns.to_datetime_utc();
        let query_past_data = request_params(&req)
            .and_then(|p| p.get(PARAM_SUBSCRIPTION_NAME))
            .is_none();

        let (start_dt, end_dt) = bound_request_dates(
            request_start(&req),
            request_end(&req),
            now_dt,
            query_past_data,
        );
        let start_ns = datetime_to_unix_nanos_or_zero(start_dt);
        let end_ns = datetime_to_unix_nanos_or_zero(end_dt);

        if start_ns > end_ns {
            anyhow::bail!(
                "Cannot dispatch request, start {start_ns} was greater than end {end_ns}"
            );
        }

        let skip_catalog_data = request_params(&req)
            .and_then(|p| p.get_bool(PARAM_SKIP_CATALOG_DATA))
            .unwrap_or(false);
        let catalog_start_dt = catalog_request_start(&req, start_dt);

        let coverage = if skip_catalog_data {
            None
        } else {
            self.catalog_coverage_for_request(
                &key,
                start_ns.as_u64(),
                end_ns.as_u64(),
                datetime_to_unix_nanos_or_zero(catalog_start_dt).as_u64(),
            )?
        };

        let (winning_catalog, mut missing_intervals) = match coverage {
            Some(coverage) => (Some(coverage.catalog), coverage.missing),
            None => (None, vec![(start_ns.as_u64(), end_ns.as_u64())]),
        };

        let client_id = req.client_id().copied();
        let venue = req.venue().copied();
        let has_client = self
            .get_client(client_id.as_ref(), venue.as_ref())
            .is_some();

        self.record_unfetched(
            &req,
            !has_client
                && missing_intervals
                    .iter()
                    .any(|&(_, end)| end == end_ns.as_u64()),
        );

        if !has_client {
            missing_intervals.clear();
        }

        let mut plan = Vec::new();

        if let Some(catalog) = winning_catalog {
            let request =
                with_dates_for_pipeline(&req, Some(catalog_start_dt), Some(end_dt), now_ns);
            plan.push(RequestLeg::Catalog { request, catalog });
        }

        for (start, end) in missing_intervals {
            let start = UnixNanos::from(start).to_datetime_utc();
            let end = UnixNanos::from(end).to_datetime_utc();
            let request = with_dates_for_pipeline(&req, Some(start), Some(end), now_ns);
            plan.push(RequestLeg::Client(request));
        }

        self.dispatch_request_plan(req, plan)
    }

    fn dispatch_batch_catalog_request(&mut self, parent: RequestCommand) -> anyhow::Result<()> {
        let ids = match &parent {
            RequestCommand::Quotes(r) => r.instrument_ids.clone(),
            RequestCommand::Trades(r) => r.instrument_ids.clone(),
            _ => unreachable!("only quote and trade lists use catalog batch planning"),
        };

        let now_ns = self.clock.borrow().timestamp_ns();
        let query_past = request_params(&parent)
            .and_then(|p| p.get(PARAM_SUBSCRIPTION_NAME))
            .is_none();
        let (start, end) = bound_request_dates(
            request_start(&parent),
            request_end(&parent),
            now_ns.to_datetime_utc(),
            query_past,
        );
        let start_ns = datetime_to_unix_nanos_or_zero(start);
        let end_ns = datetime_to_unix_nanos_or_zero(end);
        anyhow::ensure!(start_ns <= end_ns, "Request start exceeds end");
        let skip_catalog = request_params(&parent)
            .and_then(|p| p.get_bool(PARAM_SKIP_CATALOG_DATA))
            .unwrap_or(false);
        let full = vec![(start_ns.as_u64(), end_ns.as_u64())];
        let mut clients: IndexMap<(u64, u64), Vec<InstrumentId>> = IndexMap::new();
        let mut plan = Vec::new();

        for id in ids {
            let mut member = with_request_instrument_ids(&parent, vec![id]);
            self.record_unfetched(&member, false);
            let key = request_identifier(&member).expect("single quote or trade identifier");
            let mut missing = full.clone();
            if !skip_catalog
                && let Some(CatalogCoverage {
                    catalog,
                    missing: intervals,
                }) = self.catalog_coverage(&key, start_ns.as_u64(), end_ns.as_u64())?
            {
                missing = intervals;
                member = with_dates_for_pipeline(&member, Some(start), Some(end), now_ns);
                plan.push(RequestLeg::Catalog {
                    request: member,
                    catalog,
                });
            }

            for interval in missing {
                clients.entry(interval).or_default().push(id);
            }
        }

        for ((start, end), ids) in clients {
            let member = with_request_instrument_ids(&parent, ids);
            let client_id = member.client_id().copied();
            let venue = member.venue().copied();

            if self
                .get_client(client_id.as_ref(), venue.as_ref())
                .is_none()
            {
                if end == end_ns.as_u64() {
                    self.record_unfetched(&member, true);
                }

                continue;
            }

            let start = UnixNanos::from(start).to_datetime_utc();
            let end = UnixNanos::from(end).to_datetime_utc();
            let request = with_dates_for_pipeline(&member, Some(start), Some(end), now_ns);
            plan.push(RequestLeg::Client(request));
        }

        self.dispatch_request_plan(parent, plan)
    }

    // Records whether the instruments of `req` lack data which no client can fetch at the end of the
    // window being dispatched, so that the last window of a time-range request decides
    fn record_unfetched(&mut self, req: &RequestCommand, unfetched: bool) {
        let ids = match req {
            RequestCommand::Quotes(cmd) => cmd.instrument_ids.clone(),
            RequestCommand::Trades(cmd) => cmd.instrument_ids.clone(),
            RequestCommand::Bars(cmd) => cmd
                .bar_types
                .iter()
                .map(|bar_type| bar_type.instrument_id())
                .collect(),
            _ => return,
        };

        // A time-range pipeline keeps its aggregators under the parent request
        let request_id = self
            .time_range_pipeline_parent_request_id
            .get(req.request_id())
            .unwrap_or(req.request_id());

        let Some(aggregation) = self.request_bar_aggregations.get_mut(request_id) else {
            return;
        };

        for id in ids {
            if unfetched {
                aggregation.unfetched.insert(id);
            } else {
                aggregation.unfetched.remove(&id);
            }
        }
    }

    fn catalog_coverage_for_request(
        &mut self,
        key: &RequestCatalogKey,
        start: u64,
        end: u64,
        catalog_start: u64,
    ) -> anyhow::Result<Option<CatalogCoverage>> {
        let Some(mut coverage) = self.catalog_coverage(key, catalog_start, end)? else {
            return Ok(None);
        };

        // Client gaps exclude the pre-start window used to replay day-start snapshots
        if catalog_start != start {
            let catalog = self
                .catalogs
                .get_mut(&coverage.catalog)
                .expect("selected catalog is registered");
            coverage.missing = catalog_missing_intervals(catalog, start, end, key)?;
        }

        Ok(Some(coverage))
    }

    fn catalog_coverage(
        &mut self,
        key: &RequestCatalogKey,
        start: u64,
        end: u64,
    ) -> anyhow::Result<Option<CatalogCoverage>> {
        for (name, catalog) in &mut self.catalogs {
            let missing = catalog_missing_intervals(catalog, start, end, key)?;
            if missing != [(start, end)] {
                return Ok(Some(CatalogCoverage {
                    catalog: *name,
                    missing,
                }));
            }
        }

        Ok(None)
    }

    fn dispatch_request_plan(
        &mut self,
        parent: RequestCommand,
        plan: Vec<RequestLeg>,
    ) -> anyhow::Result<()> {
        let parent_id = *parent.request_id();
        self.cap_request_history(&parent_id);

        if plan.is_empty() {
            let now = self.clock.borrow().timestamp_ns();
            let (start, end) = bound_request_dates(
                request_start(&parent),
                request_end(&parent),
                now.to_datetime_utc(),
                true,
            );
            let response = build_empty_response(
                &parent,
                datetime_to_unix_nanos_or_zero(start),
                datetime_to_unix_nanos_or_zero(end),
                None,
                now,
            )?;
            self.response(response);
            return Ok(());
        }

        let worker_eligible = self.backtest_catalog_reads.active
            && match &parent {
                RequestCommand::Quotes(cmd) => cmd.instrument_ids.len() == 1,
                RequestCommand::Trades(cmd) => cmd.instrument_ids.len() == 1,
                _ => false,
            };

        self.new_request_pipeline(parent, plan.len());
        for leg in &plan {
            self.register_request_pipeline_leg(leg.request_id(), parent_id);
        }

        for leg in plan {
            let request_id = leg.request_id();
            let result = match leg {
                RequestLeg::Catalog { request, catalog } => {
                    self.dispatch_catalog_leg(request, catalog, worker_eligible)
                }
                RequestLeg::Client(request) => self.dispatch_request_to_client(request).map(|_| ()),
                RequestLeg::Response(response) => {
                    self.response(response);
                    Ok(())
                }
            };

            if let Err(e) = result {
                self.request_failed(DataRequestFailed {
                    request_id,
                    reason: e.to_string(),
                    response: None,
                });
            }
        }

        Ok(())
    }

    /// Enables worker-backed reads while the backtest can settle catalog replies.
    #[doc(hidden)]
    pub fn set_backtest_catalog_reads_active(&mut self, active: bool) {
        self.backtest_catalog_reads.active = active;
    }

    /// Completes pending reads using the backtest's synchronous reader.
    ///
    /// Calls `check` after delivering a reply and before continuing a time-range request.
    ///
    /// # Errors
    ///
    /// Returns an error if the worker times out or `check` fails.
    #[doc(hidden)]
    pub fn settle_backtest_catalog_reads(
        &mut self,
        mut read: impl FnMut(
            &CatalogWorker,
            CatalogQuery,
            &mut dyn FnMut(DataBatch) -> anyhow::Result<()>,
        ) -> anyhow::Result<()>,
        check: impl Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.backtest_catalog_reads.time_range_continuations = Some(VecDeque::new());

        while let Some(leg) = self.backtest_catalog_reads.pending.pop_front() {
            let catalog = leg.catalog;
            let request_id = *leg.request.request_id();
            let result = self
                .settle_catalog_leg(leg, &mut read)
                .and_then(|()| self.resume_backtest_time_range_requests(&check));

            if let Err(e) = result {
                for (_, worker) in self.backtest_catalog_reads.workers.drain() {
                    worker.abandon();
                }

                self.clear_request_state();
                return Err(e.context(format!(
                    "Timed out settling catalog {catalog} for request {request_id}"
                )));
            }
        }

        self.backtest_catalog_reads.time_range_continuations = None;
        Ok(())
    }

    fn resume_backtest_time_range_requests(
        &mut self,
        check: impl Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        loop {
            check()?;

            let Some((parent_id, data_received)) = self
                .backtest_catalog_reads
                .time_range_continuations
                .as_mut()
                .and_then(VecDeque::pop_front)
            else {
                return Ok(());
            };

            self.continue_time_range_pipeline_request(parent_id, data_received);
        }
    }

    /// Discards pending catalog reads and stops their workers.
    #[doc(hidden)]
    pub fn cancel_backtest_catalog_reads(&mut self) {
        let reads = &mut self.backtest_catalog_reads;
        reads.active = false;
        reads.time_range_continuations = None;
        reads.pending.clear();
        reads.workers.clear();
    }

    pub(super) fn defer_backtest_time_range_request(
        &mut self,
        parent_id: UUID4,
        data_received: bool,
    ) -> bool {
        let Some(continuations) = &mut self.backtest_catalog_reads.time_range_continuations else {
            return false;
        };

        continuations.push_back((parent_id, data_received));
        true
    }

    fn dispatch_catalog_leg(
        &mut self,
        leg: RequestCommand,
        catalog: Ustr,
        worker_eligible: bool,
    ) -> anyhow::Result<()> {
        let context = self.catalog_response_context(&leg);

        if worker_eligible && self.prepare_backtest_catalog_worker(catalog)? {
            self.backtest_catalog_reads
                .pending
                .push_back(BacktestCatalogLeg {
                    request: leg,
                    catalog,
                    context,
                });

            return Ok(());
        }

        let response = self.query_catalog_leg(&leg, catalog, context)?;
        self.response(response);
        Ok(())
    }

    fn prepare_backtest_catalog_worker(&mut self, name: Ustr) -> anyhow::Result<bool> {
        let reads = &mut self.backtest_catalog_reads;
        if reads.workers.contains_key(&name) {
            return Ok(true);
        }

        let catalog = self.catalogs.get(&name).ok_or_else(|| {
            anyhow::anyhow!("Catalog {name} disappeared between intervals query and read")
        })?;

        let Some(catalog) = catalog.fork_query_catalog()? else {
            return Ok(false);
        };

        let worker = CatalogWorker::try_start_for_reads(catalog)
            .with_context(|| format!("failed to start the worker for catalog {name}"))?;

        reads.workers.insert(name, worker);
        Ok(true)
    }

    fn settle_catalog_leg(
        &mut self,
        leg: BacktestCatalogLeg,
        read: &mut impl FnMut(
            &CatalogWorker,
            CatalogQuery,
            &mut dyn FnMut(DataBatch) -> anyhow::Result<()>,
        ) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let BacktestCatalogLeg {
            request,
            catalog,
            context,
        } = leg;
        let request_id = *request.request_id();
        let mut received = false;

        let worker = self
            .backtest_catalog_reads
            .workers
            .remove(&catalog)
            .expect("pending catalog read has a worker");

        let result = tick_catalog_query(&request, context)
            .and_then(|query| {
                read(&worker, query, &mut |batch| {
                    let response = tick_catalog_response(&request, Some(batch), context)?;
                    self.response_envelope(DataResponseEnvelope::new(response, false, None));
                    received = true;
                    Ok(())
                })
            })
            .and_then(|()| {
                if received {
                    Ok(DataResponseEnvelope::terminal(request_id, None))
                } else {
                    tick_catalog_response(&request, None, context)
                        .map(|response| DataResponseEnvelope::new(response, true, None))
                }
            });

        self.backtest_catalog_reads.workers.insert(catalog, worker);

        match result {
            Err(e) if e.is::<CatalogReadTimeout>() => Err(e),
            result => {
                match result {
                    Ok(envelope) => self.response_envelope(envelope),
                    Err(e) => self.request_failed(DataRequestFailed {
                        request_id,
                        reason: e.to_string(),
                        response: None,
                    }),
                }

                Ok(())
            }
        }
    }

    fn catalog_response_context(&mut self, leg: &RequestCommand) -> CatalogResponseContext {
        let ts_init = self.clock.borrow().timestamp_ns();

        CatalogResponseContext {
            start: request_start(leg)
                .map(datetime_to_unix_nanos_or_zero)
                .expect("catalog leg has bounded start"),
            end: request_end(leg)
                .map(datetime_to_unix_nanos_or_zero)
                .expect("catalog leg has bounded end"),
            client_id: self
                .get_client(leg.client_id(), leg.venue())
                .map(|value| value.client_id()),
            ts_init,
        }
    }

    fn query_catalog_leg(
        &mut self,
        leg: &RequestCommand,
        catalog_name: Ustr,
        context: CatalogResponseContext,
    ) -> anyhow::Result<DataResponse> {
        let CatalogResponseContext {
            start: start_ns,
            end: end_ns,
            client_id: used_client_id,
            ts_init,
        } = context;

        let catalog = self.catalogs.get_mut(&catalog_name).ok_or_else(|| {
            anyhow::anyhow!("Catalog {catalog_name} disappeared between intervals query and read")
        })?;

        match leg {
            RequestCommand::Quotes(_) | RequestCommand::Trades(_) => {
                let batch = catalog.query_batch(&tick_catalog_query(leg, context)?)?;
                tick_catalog_response(leg, Some(batch), context)
            }
            RequestCommand::FundingRates(cmd) => {
                let data = funding_rates_from_query_result(
                    catalog.query_batch(
                        &CatalogQuery::new(NautilusDataType::FundingRateUpdate)
                            .with_identifiers(Some(vec![cmd.single_instrument_id()?.to_string()]))
                            .with_range(Some(start_ns), Some(end_ns)),
                    )?,
                )?;
                build_funding_rates_catalog_response(
                    cmd,
                    data,
                    start_ns,
                    end_ns,
                    used_client_id,
                    ts_init,
                )
            }
            RequestCommand::Bars(cmd) => {
                let data = bars_from_query_result(
                    catalog.query_batch(
                        &CatalogQuery::new(NautilusDataType::Bar)
                            .with_identifiers(Some(vec![cmd.single_bar_type()?.to_string()]))
                            .with_range(Some(start_ns), Some(end_ns)),
                    )?,
                )?;
                build_bars_catalog_response(cmd, data, start_ns, end_ns, used_client_id, ts_init)
            }
            RequestCommand::Data(cmd) => {
                let identifiers = cmd
                    .data_type
                    .identifier()
                    .map(|identifier| vec![identifier.to_string()]);
                let where_clause = request_filter_expr(cmd.params.as_ref());
                let data = catalog.query_batch(
                    &CatalogQuery::new(NautilusDataType::Custom {
                        type_name: cmd.data_type.type_name().to_string(),
                    })
                    .with_identifiers(identifiers)
                    .with_range(Some(start_ns), Some(end_ns))
                    .with_where_clause(where_clause),
                )?;
                Ok(build_custom_data_catalog_response(
                    cmd,
                    custom_data_from_query_result(data)?,
                    start_ns,
                    end_ns,
                    ts_init,
                ))
            }
            RequestCommand::BookDeltas(cmd) => {
                let data = order_book_deltas_from_query_result(
                    catalog.query_batch(
                        &CatalogQuery::new(NautilusDataType::OrderBookDelta)
                            .with_identifiers(Some(vec![cmd.single_instrument_id()?.to_string()]))
                            .with_range(Some(start_ns), Some(end_ns)),
                    )?,
                )?;
                build_book_deltas_catalog_response(
                    cmd,
                    data,
                    start_ns,
                    end_ns,
                    used_client_id,
                    ts_init,
                )
            }
            RequestCommand::BookDepth(cmd) => {
                let data = order_book_depths_from_query_result(
                    catalog.query_batch(
                        &CatalogQuery::new(NautilusDataType::OrderBookDepth)
                            .with_identifiers(Some(vec![cmd.single_instrument_id()?.to_string()]))
                            .with_range(Some(start_ns), Some(end_ns)),
                    )?,
                )?;
                build_book_depth_catalog_response(
                    cmd,
                    data,
                    start_ns,
                    end_ns,
                    used_client_id,
                    ts_init,
                )
            }
            _ => {
                anyhow::bail!("query_catalog_leg called with non-catalog-eligible variant {leg:?}")
            }
        }
    }

    fn dispatch_instrument_catalog_request(&mut self, req: RequestCommand) -> anyhow::Result<()> {
        match req {
            RequestCommand::Instrument(cmd) => self.dispatch_instrument_request(cmd),
            RequestCommand::Instruments(cmd) => self.dispatch_instruments_request(cmd),
            _ => self.dispatch_request_to_client(req).map(|_| ()),
        }
    }

    fn dispatch_instrument_request(&mut self, cmd: RequestInstrument) -> anyhow::Result<()> {
        if cmd.instrument_ids.len() > 1 {
            return self.dispatch_instrument_list(cmd);
        }

        let force_instrument_update = cmd
            .params
            .as_ref()
            .and_then(|params| params.get_bool(PARAM_FORCE_INSTRUMENT_UPDATE))
            .unwrap_or(false);

        if force_instrument_update {
            return self
                .dispatch_request_to_client(RequestCommand::Instrument(cmd))
                .map(|_| ());
        }

        let identifier = cmd.single_instrument_id()?.to_string();
        let now_ns = self.clock.borrow().timestamp_ns();
        let used_client_id = self
            .get_client(
                cmd.client_id.as_ref(),
                Some(&cmd.single_instrument_id()?.venue),
            )
            .map(|client| client.client_id());
        let (start_dt, end_dt) =
            bound_request_dates(cmd.start, cmd.end, now_ns.to_datetime_utc(), true);
        let start_ns = datetime_to_unix_nanos_or_zero(start_dt);
        let end_ns = datetime_to_unix_nanos_or_zero(end_dt);
        let start = Some(start_ns);
        let end = cmd.end.map(datetime_to_unix_nanos_or_zero);

        for catalog in self.catalogs.values_mut() {
            let data = latest_instruments(
                catalog.instruments(
                    &CatalogInstrumentQuery::new()
                        .with_instrument_ids(Some(vec![identifier.clone()]))
                        .with_range(start, end),
                )?,
            );

            if let Some(instrument) = data.into_iter().next() {
                let response = DataResponse::Instrument(Box::new(InstrumentResponse::new(
                    cmd.request_id,
                    resolve_response_client_id(cmd.client_id, used_client_id),
                    cmd.single_instrument_id()?,
                    instrument,
                    Some(start_ns),
                    Some(end_ns),
                    now_ns,
                    Some(catalog_response_params(cmd.params.as_ref())),
                )));
                self.inflight_requests
                    .insert(cmd.request_id, RequestCommand::Instrument(cmd));
                self.response(response);
                return Ok(());
            }
        }

        self.dispatch_request_to_client(RequestCommand::Instrument(cmd))
            .map(|_| ())
    }

    fn dispatch_instrument_list(&mut self, command: RequestInstrument) -> anyhow::Result<()> {
        let parent = RequestCommand::Instrument(command.clone());
        let force = command
            .params
            .as_ref()
            .and_then(|p| p.get_bool(PARAM_FORCE_INSTRUMENT_UPDATE))
            .unwrap_or(false);

        if force {
            return self.dispatch_request_to_client(parent).map(|_| ());
        }

        let now = self.clock.borrow().timestamp_ns();
        let (start, end) =
            bound_request_dates(command.start, command.end, now.to_datetime_utc(), true);
        let start_ns = datetime_to_unix_nanos_or_zero(start);
        let end_ns = datetime_to_unix_nanos_or_zero(end);
        let mut missing = Vec::new();
        let mut plan = Vec::new();

        for id in &command.instrument_ids {
            let mut instrument = None;

            for catalog in self.catalogs.values_mut() {
                let query = CatalogInstrumentQuery::new()
                    .with_instrument_ids(Some(vec![id.to_string()]))
                    .with_range(
                        Some(start_ns),
                        command.end.map(datetime_to_unix_nanos_or_zero),
                    );
                instrument = latest_instruments(catalog.instruments(&query)?)
                    .into_iter()
                    .find(|value| value.id() == *id);

                if instrument.is_some() {
                    break;
                }
            }

            if let Some(instrument) = instrument {
                let response = InstrumentResponse::new(
                    UUID4::new(),
                    command
                        .client_id
                        .unwrap_or_else(|| ClientId::new(CATALOG_CLIENT_ID)),
                    *id,
                    instrument,
                    Some(start_ns),
                    Some(end_ns),
                    now,
                    Some(catalog_response_params(command.params.as_ref())),
                );
                plan.push(RequestLeg::Response(DataResponse::Instrument(Box::new(
                    response,
                ))));
            } else {
                missing.push(*id);
            }
        }

        if !missing.is_empty() {
            let mut child = command;
            child.request_id = UUID4::new();
            child.instrument_ids = missing;
            plan.push(RequestLeg::Client(RequestCommand::Instrument(child)));
        }

        self.dispatch_request_plan(parent, plan)
    }

    fn dispatch_instruments_request(&mut self, cmd: RequestInstruments) -> anyhow::Result<()> {
        let update_catalog = cmd
            .params
            .as_ref()
            .and_then(|params| params.get_bool(PARAM_UPDATE_CATALOG))
            .unwrap_or(false);
        let force_instrument_update = cmd
            .params
            .as_ref()
            .and_then(|params| params.get_bool(PARAM_FORCE_INSTRUMENT_UPDATE))
            .unwrap_or(false);

        if update_catalog || force_instrument_update {
            return self
                .dispatch_request_to_client(RequestCommand::Instruments(cmd))
                .map(|_| ());
        }

        let now_ns = self.clock.borrow().timestamp_ns();
        let used_client_id = self
            .get_client(cmd.client_id.as_ref(), cmd.venue.as_ref())
            .map(|client| client.client_id());
        let (start_dt, _) = bound_request_dates(cmd.start, cmd.end, now_ns.to_datetime_utc(), true);
        let start = Some(datetime_to_unix_nanos_or_zero(start_dt));
        let end = cmd.end.map(datetime_to_unix_nanos_or_zero);
        let mut data = Vec::new();

        for catalog in self.catalogs.values_mut() {
            data.extend(
                catalog.instruments(
                    &CatalogInstrumentQuery::new()
                        .with_range(start, end)
                        .with_where_clause(request_filter_expr(cmd.params.as_ref())),
                )?,
            );
        }

        if let Some(venue) = cmd.venue {
            data.retain(|instrument| instrument.venue() == venue);
        }

        if instrument_only_last(cmd.params.as_ref()) {
            data = latest_instruments(data);
        }

        let response = DataResponse::Instruments(InstrumentsResponse::new(
            cmd.request_id,
            resolve_response_client_id(cmd.client_id, used_client_id),
            instrument_response_venue(cmd.venue, &data),
            data,
            // Report the queried window: results sorted by ID cannot be trimmed by `ts_init`
            start,
            end,
            now_ns,
            Some(catalog_response_params(cmd.params.as_ref())),
        ));
        self.inflight_requests
            .insert(cmd.request_id, RequestCommand::Instruments(cmd));
        self.response(response);
        Ok(())
    }
}

struct RequestCatalogKey {
    data_type: NautilusDataType,
    identifier: Option<String>,
}

fn response_write_bounds(
    request: &RequestCommand,
    response: &DataResponse,
) -> (Option<UnixNanos>, Option<UnixNanos>) {
    (
        request_start(request)
            .map(datetime_to_unix_nanos_or_zero)
            .or(response.start()),
        request_end(request)
            .map(datetime_to_unix_nanos_or_zero)
            .or(response.end()),
    )
}

fn response_batches(response: &DataResponse) -> anyhow::Result<Vec<(Option<String>, DataBatch)>> {
    let batches = match response {
        DataResponse::Quotes(r) => response_instrument_batches(
            &r.instrument_ids,
            &r.data,
            |row| row.instrument_id,
            DataBatch::Quote,
        ),
        DataResponse::Trades(r) => response_instrument_batches(
            &r.instrument_ids,
            &r.data,
            |row| row.instrument_id,
            DataBatch::Trade,
        ),
        DataResponse::BookDeltas(r) => vec![(
            Some(r.instrument_id.to_string()),
            DataBatch::BookDelta(r.data.clone()),
        )],
        DataResponse::BookDepth(r) => vec![(
            Some(r.instrument_id.to_string()),
            DataBatch::BookDepth(r.data.clone()),
        )],
        DataResponse::FundingRates(r) => vec![(
            Some(r.instrument_id.to_string()),
            DataBatch::FundingRate(r.data.clone()),
        )],
        DataResponse::Bars(r) => {
            vec![(Some(r.bar_type.to_string()), DataBatch::Bar(r.data.clone()))]
        }
        DataResponse::Data(r) => {
            let values = if let Some(data) = r.data.downcast_ref::<Vec<CustomData>>() {
                data.clone()
            } else if let Some(data) = r.data.downcast_ref::<CustomData>() {
                vec![data.clone()]
            } else {
                anyhow::bail!("Custom response payload is not catalog data");
            };

            vec![(
                r.data_type.identifier().map(String::from),
                DataBatch::Custom(values.into()),
            )]
        }
        _ => Vec::new(),
    };

    Ok(batches)
}

fn response_instrument_batches<T: Copy>(
    requested: &[InstrumentId],
    data: &BatchView<T>,
    instrument_id: impl Fn(&T) -> InstrumentId,
    into_batch: impl Fn(BatchView<T>) -> DataBatch,
) -> Vec<(Option<String>, DataBatch)> {
    let ids = response_instrument_ids(requested, data.iter().map(&instrument_id));
    let single = ids.len() == 1;
    ids.into_iter()
        .map(|id| {
            let data = if single {
                data.clone()
            } else {
                data.iter()
                    .filter(|row| instrument_id(row) == id)
                    .copied()
                    .collect::<Vec<_>>()
                    .into()
            };

            (Some(id.to_string()), into_batch(data))
        })
        .collect()
}

#[derive(Debug, Default)]
pub(super) struct BacktestCatalogReads {
    active: bool,
    time_range_continuations: Option<VecDeque<(UUID4, bool)>>,
    pending: VecDeque<BacktestCatalogLeg>,
    workers: AHashMap<Ustr, CatalogWorker>,
}

#[derive(Debug)]
struct BacktestCatalogLeg {
    request: RequestCommand,
    catalog: Ustr,
    context: CatalogResponseContext,
}

#[derive(Clone, Copy, Debug)]
struct CatalogResponseContext {
    start: UnixNanos,
    end: UnixNanos,
    client_id: Option<ClientId>,
    ts_init: UnixNanos,
}

struct CatalogCoverage {
    catalog: Ustr,
    missing: Vec<(u64, u64)>,
}

enum RequestLeg {
    Catalog {
        request: RequestCommand,
        catalog: Ustr,
    },
    Client(RequestCommand),
    Response(DataResponse),
}

impl RequestLeg {
    fn request_id(&self) -> UUID4 {
        match self {
            Self::Catalog { request, .. } | Self::Client(request) => *request.request_id(),
            Self::Response(response) => *response.correlation_id(),
        }
    }
}

fn with_request_instrument_ids(parent: &RequestCommand, ids: Vec<InstrumentId>) -> RequestCommand {
    let mut request = parent.clone();
    match &mut request {
        RequestCommand::Quotes(r) => r.instrument_ids = ids,
        RequestCommand::Trades(r) => r.instrument_ids = ids,
        _ => unreachable!("catalog batch planning only supports quotes and trades"),
    }

    request
}

pub(super) fn is_date_range_variant(req: &RequestCommand) -> bool {
    matches!(
        req,
        RequestCommand::Data(_)
            | RequestCommand::Instrument(_)
            | RequestCommand::Instruments(_)
            | RequestCommand::Quotes(_)
            | RequestCommand::Trades(_)
            | RequestCommand::FundingRates(_)
            | RequestCommand::Bars(_)
            | RequestCommand::BookDeltas(_)
            | RequestCommand::BookDepth(_)
    )
}

fn request_identifier(req: &RequestCommand) -> Option<RequestCatalogKey> {
    match req {
        RequestCommand::Data(cmd) => Some(RequestCatalogKey {
            data_type: NautilusDataType::Custom {
                type_name: cmd.data_type.type_name().to_string(),
            },
            identifier: cmd.data_type.identifier().map(String::from),
        }),
        RequestCommand::Quotes(cmd) => Some(RequestCatalogKey::new(
            NautilusDataType::QuoteTick,
            Some(cmd.single_instrument_id().ok()?.to_string()),
        )),
        RequestCommand::Trades(cmd) => Some(RequestCatalogKey::new(
            NautilusDataType::TradeTick,
            Some(cmd.single_instrument_id().ok()?.to_string()),
        )),
        RequestCommand::FundingRates(cmd) => Some(RequestCatalogKey::new(
            NautilusDataType::FundingRateUpdate,
            Some(cmd.single_instrument_id().ok()?.to_string()),
        )),
        RequestCommand::Bars(cmd) => Some(RequestCatalogKey::new(
            NautilusDataType::Bar,
            Some(cmd.single_bar_type().ok()?.to_string()),
        )),
        RequestCommand::BookDeltas(cmd) => Some(RequestCatalogKey::new(
            NautilusDataType::OrderBookDelta,
            Some(cmd.single_instrument_id().ok()?.to_string()),
        )),
        RequestCommand::BookDepth(cmd) => Some(RequestCatalogKey::new(
            NautilusDataType::OrderBookDepth,
            Some(cmd.single_instrument_id().ok()?.to_string()),
        )),
        _ => None,
    }
}

impl RequestCatalogKey {
    fn new(data_type: NautilusDataType, identifier: Option<String>) -> Self {
        Self {
            data_type,
            identifier,
        }
    }

    fn catalog_data_type(&self) -> NautilusDataType {
        self.data_type.clone()
    }
}

fn catalog_missing_intervals(
    catalog: &mut DataCatalog,
    start: u64,
    end: u64,
    key: &RequestCatalogKey,
) -> anyhow::Result<Vec<(u64, u64)>> {
    catalog.get_missing_intervals_for_request(
        UnixNanos::from(start),
        UnixNanos::from(end),
        key.catalog_data_type(),
        key.identifier.as_deref(),
    )
}

fn tick_catalog_query(
    leg: &RequestCommand,
    context: CatalogResponseContext,
) -> anyhow::Result<CatalogQuery> {
    let key = request_identifier(leg)
        .ok_or_else(|| anyhow::anyhow!("Catalog tick query requires one instrument"))?;
    Ok(CatalogQuery::new(key.data_type)
        .with_identifiers(key.identifier.map(|identifier| vec![identifier]))
        .with_range(Some(context.start), Some(context.end)))
}

fn tick_catalog_response(
    leg: &RequestCommand,
    batch: Option<DataBatch>,
    context: CatalogResponseContext,
) -> anyhow::Result<DataResponse> {
    let CatalogResponseContext {
        start,
        end,
        client_id,
        ts_init,
    } = context;

    match leg {
        RequestCommand::Quotes(cmd) => Ok(build_quotes_catalog_response(
            cmd,
            batch
                .map(quotes_from_query_result)
                .transpose()?
                .unwrap_or_else(|| Vec::new().into()),
            start,
            end,
            client_id,
            ts_init,
        )),
        RequestCommand::Trades(cmd) => Ok(build_trades_catalog_response(
            cmd,
            batch
                .map(trades_from_query_result)
                .transpose()?
                .unwrap_or_else(|| Vec::new().into()),
            start,
            end,
            client_id,
            ts_init,
        )),
        _ => anyhow::bail!("Catalog tick reply requires a quote or trade request"),
    }
}

fn quotes_from_query_result(data: DataBatch) -> anyhow::Result<BatchView<QuoteTick>> {
    match data {
        DataBatch::Quote(data) => Ok(data),
        _ => anyhow::bail!("expected a Quote batch, found another data batch variant"),
    }
}

fn trades_from_query_result(data: DataBatch) -> anyhow::Result<BatchView<TradeTick>> {
    match data {
        DataBatch::Trade(data) => Ok(data),
        _ => anyhow::bail!("expected a Trade batch, found another data batch variant"),
    }
}

fn funding_rates_from_query_result(
    data: DataBatch,
) -> anyhow::Result<BatchView<FundingRateUpdate>> {
    match data {
        DataBatch::FundingRate(data) => Ok(data),
        _ => anyhow::bail!("expected a FundingRate batch, found another data batch variant"),
    }
}

fn bars_from_query_result(data: DataBatch) -> anyhow::Result<BatchView<Bar>> {
    match data {
        DataBatch::Bar(data) => Ok(data),
        _ => anyhow::bail!("expected a Bar batch, found another data batch variant"),
    }
}

fn order_book_deltas_from_query_result(
    data: DataBatch,
) -> anyhow::Result<BatchView<OrderBookDelta>> {
    match data {
        DataBatch::BookDelta(data) => Ok(data),
        _ => anyhow::bail!("expected a BookDelta batch, found another data batch variant"),
    }
}

fn order_book_depths_from_query_result(
    data: DataBatch,
) -> anyhow::Result<BatchView<OrderBookDepth>> {
    match data {
        DataBatch::BookDepth(data) => Ok(data),
        _ => anyhow::bail!("expected a BookDepth batch, found another data batch variant"),
    }
}

fn request_limit(request: &RequestCommand) -> Option<std::num::NonZeroUsize> {
    match request {
        RequestCommand::Quotes(r) => r.limit,
        RequestCommand::Trades(r) => r.limit,
        RequestCommand::Bars(r) => r.limit,
        RequestCommand::FundingRates(r) => r.limit,
        RequestCommand::BookDeltas(r) => r.limit,
        RequestCommand::BookDepth(r) => r.limit,
        RequestCommand::Data(r) => r.limit,
        _ => None,
    }
}

fn request_has_schema(request: &RequestCommand) -> bool {
    matches!(
        request,
        RequestCommand::Quotes(_) | RequestCommand::Trades(_)
    ) && request_params(request).is_some_and(|params| params.contains_key("schema"))
}

fn request_contains_batch(
    request: &RequestCommand,
    identifier: Option<&str>,
    batch: &DataBatch,
) -> bool {
    let contains = |ids: &[InstrumentId]| {
        identifier
            .and_then(|value| value.parse::<InstrumentId>().ok())
            .is_some_and(|id| ids.contains(&id))
    };

    match (request, batch) {
        (RequestCommand::Quotes(r), DataBatch::Quote(_)) => contains(&r.instrument_ids),
        (RequestCommand::Trades(r), DataBatch::Trade(_)) => contains(&r.instrument_ids),
        (RequestCommand::BookDeltas(r), DataBatch::BookDelta(rows)) => {
            contains(&r.instrument_ids)
                && rows
                    .iter()
                    .all(|row| r.instrument_ids.contains(&row.instrument_id))
        }
        (RequestCommand::BookDepth(r), DataBatch::BookDepth(rows)) => {
            contains(&r.instrument_ids)
                && rows
                    .iter()
                    .all(|row| r.instrument_ids.contains(&row.instrument_id))
        }
        (RequestCommand::FundingRates(r), DataBatch::FundingRate(rows)) => {
            contains(&r.instrument_ids)
                && rows
                    .iter()
                    .all(|row| r.instrument_ids.contains(&row.instrument_id))
        }
        (RequestCommand::Bars(r), DataBatch::Bar(rows)) => {
            identifier
                .and_then(|value| value.parse::<BarType>().ok())
                .is_some_and(|bar_type| r.bar_types.contains(&bar_type))
                && rows.iter().all(|row| r.bar_types.contains(&row.bar_type))
        }
        (RequestCommand::Data(_), DataBatch::Custom(_)) => {
            request_identifier(request).is_some_and(|key| key.identifier.as_deref() == identifier)
        }
        _ => false,
    }
}

fn response_instrument_ids(
    requested: &[InstrumentId],
    actual: impl Iterator<Item = InstrumentId>,
) -> Vec<InstrumentId> {
    let actual = actual.collect::<AHashSet<_>>();
    if actual.iter().all(|id| requested.contains(id)) {
        return requested.to_vec();
    }

    let mut ids = actual.into_iter().collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

fn request_start(req: &RequestCommand) -> Option<Timestamp> {
    match req {
        RequestCommand::Data(cmd) => cmd.start,
        RequestCommand::Instrument(cmd) => cmd.start,
        RequestCommand::Instruments(cmd) => cmd.start,
        RequestCommand::Quotes(cmd) => cmd.start,
        RequestCommand::Trades(cmd) => cmd.start,
        RequestCommand::FundingRates(cmd) => cmd.start,
        RequestCommand::Bars(cmd) => cmd.start,
        RequestCommand::BookDeltas(cmd) => cmd.start,
        RequestCommand::BookDepth(cmd) => cmd.start,
        _ => None,
    }
}

fn request_end(req: &RequestCommand) -> Option<Timestamp> {
    match req {
        RequestCommand::Data(cmd) => cmd.end,
        RequestCommand::Instrument(cmd) => cmd.end,
        RequestCommand::Instruments(cmd) => cmd.end,
        RequestCommand::Quotes(cmd) => cmd.end,
        RequestCommand::Trades(cmd) => cmd.end,
        RequestCommand::FundingRates(cmd) => cmd.end,
        RequestCommand::Bars(cmd) => cmd.end,
        RequestCommand::BookDeltas(cmd) => cmd.end,
        RequestCommand::BookDepth(cmd) => cmd.end,
        _ => None,
    }
}

fn request_filter_expr(params: Option<&Params>) -> Option<String> {
    params
        .and_then(|params| params.get_str("filter_expr"))
        .filter(|filter_expr| !filter_expr.is_empty())
        .map(ToString::to_string)
}

fn bound_request_dates(
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    now: Timestamp,
    query_past_data: bool,
) -> (Timestamp, Timestamp) {
    let zero = Timestamp::UNIX_EPOCH;
    let mut start = start.unwrap_or(zero);
    let mut end = end.unwrap_or(now);

    if query_past_data {
        if start > now {
            start = now;
        }

        if end > now {
            end = now;
        }
    }

    (start, end)
}

fn datetime_to_unix_nanos_or_zero(dt: Timestamp) -> UnixNanos {
    UnixNanos::from(u64::try_from(dt.as_nanosecond().max(0)).unwrap_or(0))
}

fn catalog_request_start(request: &RequestCommand, start: Timestamp) -> Timestamp {
    // The parent keeps its requested start so fan-in trims the replayed snapshot window
    if matches!(request, RequestCommand::BookDeltas(_))
        && request_params(request)
            .and_then(|p| p.get_bool(PARAM_FROM_DAY_START))
            .unwrap_or(true)
    {
        floor_to_utc_day(start)
    } else {
        start
    }
}

fn floor_to_utc_day(dt: Timestamp) -> Timestamp {
    let midnight = jiff::tz::Offset::UTC.to_datetime(dt).date().at(0, 0, 0, 0);
    jiff::tz::Offset::UTC
        .to_timestamp(midnight)
        .expect("midnight UTC is always valid")
}

fn with_dates_for_pipeline(
    req: &RequestCommand,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    ts_init: UnixNanos,
) -> RequestCommand {
    let new_id = UUID4::new();

    match req {
        RequestCommand::Quotes(cmd) => RequestCommand::Quotes(RequestQuotes {
            instrument_ids: cmd.instrument_ids.clone(),
            start,
            end,
            limit: cmd.limit,
            client_id: cmd.client_id,
            request_id: new_id,
            ts_init,
            params: cmd.params.clone(),
        }),
        RequestCommand::Trades(cmd) => RequestCommand::Trades(RequestTrades {
            instrument_ids: cmd.instrument_ids.clone(),
            start,
            end,
            limit: cmd.limit,
            client_id: cmd.client_id,
            request_id: new_id,
            ts_init,
            params: cmd.params.clone(),
        }),
        RequestCommand::FundingRates(cmd) => RequestCommand::FundingRates(RequestFundingRates {
            instrument_ids: cmd.instrument_ids.clone(),
            start,
            end,
            limit: cmd.limit,
            client_id: cmd.client_id,
            request_id: new_id,
            ts_init,
            params: cmd.params.clone(),
        }),
        RequestCommand::BookDeltas(cmd) => RequestCommand::BookDeltas(RequestBookDeltas {
            instrument_ids: cmd.instrument_ids.clone(),
            start,
            end,
            limit: cmd.limit,
            client_id: cmd.client_id,
            request_id: new_id,
            ts_init,
            params: cmd.params.clone(),
        }),
        RequestCommand::BookDepth(cmd) => RequestCommand::BookDepth(RequestBookDepth {
            instrument_ids: cmd.instrument_ids.clone(),
            start,
            end,
            limit: cmd.limit,
            depth: cmd.depth,
            client_id: cmd.client_id,
            request_id: new_id,
            ts_init,
            params: cmd.params.clone(),
        }),
        RequestCommand::Data(cmd) => RequestCommand::Data(RequestCustomData {
            client_id: cmd.client_id,
            data_type: cmd.data_type.clone(),
            start,
            end,
            limit: cmd.limit,
            request_id: new_id,
            ts_init,
            params: cmd.params.clone(),
        }),
        RequestCommand::Bars(cmd) => RequestCommand::Bars(RequestBars {
            bar_types: cmd.bar_types.clone(),
            start,
            end,
            limit: cmd.limit,
            client_id: cmd.client_id,
            request_id: new_id,
            ts_init,
            params: cmd.params.clone(),
        }),
        // `Join` and the non-date-range variants should never reach this path; the dispatcher
        // gates on `is_date_range_variant` first. Cloning preserves behavior if a caller
        // reaches this arm.
        _ => req.clone(),
    }
}

fn build_empty_response(
    req: &RequestCommand,
    start: UnixNanos,
    end: UnixNanos,
    used_client_id: Option<ClientId>,
    ts_init: UnixNanos,
) -> anyhow::Result<DataResponse> {
    let response = match req {
        RequestCommand::Data(cmd) => DataResponse::Data(CustomDataResponse::new(
            cmd.request_id,
            cmd.client_id,
            None,
            cmd.data_type.clone(),
            Vec::<CustomData>::new(),
            Some(start),
            Some(end),
            ts_init,
            cmd.params.clone(),
        )),
        RequestCommand::Quotes(cmd) => DataResponse::Quotes(QuotesResponse::new(
            cmd.request_id,
            resolve_response_client_id(cmd.client_id, used_client_id),
            cmd.instrument_ids.clone(),
            Vec::new(),
            Some(start),
            Some(end),
            ts_init,
            cmd.params.clone(),
        )),
        RequestCommand::Trades(cmd) => DataResponse::Trades(TradesResponse::new(
            cmd.request_id,
            resolve_response_client_id(cmd.client_id, used_client_id),
            cmd.instrument_ids.clone(),
            Vec::new(),
            Some(start),
            Some(end),
            ts_init,
            cmd.params.clone(),
        )),
        RequestCommand::FundingRates(cmd) => DataResponse::FundingRates(FundingRatesResponse::new(
            cmd.request_id,
            resolve_response_client_id(cmd.client_id, used_client_id),
            cmd.single_instrument_id()?,
            Vec::new(),
            Some(start),
            Some(end),
            ts_init,
            cmd.params.clone(),
        )),
        RequestCommand::Bars(cmd) => DataResponse::Bars(BarsResponse::new(
            cmd.request_id,
            resolve_response_client_id(cmd.client_id, used_client_id),
            cmd.single_bar_type()?,
            Vec::new(),
            Some(start),
            Some(end),
            ts_init,
            cmd.params.clone(),
        )),
        RequestCommand::BookDeltas(cmd) => DataResponse::BookDeltas(BookDeltasResponse::new(
            cmd.request_id,
            resolve_response_client_id(cmd.client_id, used_client_id),
            cmd.single_instrument_id()?,
            Vec::new(),
            Some(start),
            Some(end),
            ts_init,
            cmd.params.clone(),
        )),
        RequestCommand::BookDepth(cmd) => DataResponse::BookDepth(BookDepthResponse::new(
            cmd.request_id,
            resolve_response_client_id(cmd.client_id, used_client_id),
            cmd.single_instrument_id()?,
            Vec::new(),
            Some(start),
            Some(end),
            ts_init,
            cmd.params.clone(),
        )),
        _ => {
            anyhow::bail!("Cannot build empty catalog response for non-catalog-eligible request")
        }
    };

    Ok(response)
}

fn build_quotes_catalog_response(
    cmd: &RequestQuotes,
    data: BatchView<QuoteTick>,
    start: UnixNanos,
    end: UnixNanos,
    used_client_id: Option<ClientId>,
    ts_init: UnixNanos,
) -> DataResponse {
    let params = catalog_response_params(cmd.params.as_ref());
    DataResponse::Quotes(QuotesResponse::new(
        cmd.request_id,
        resolve_response_client_id(cmd.client_id, used_client_id),
        cmd.instrument_ids.clone(),
        data,
        Some(start),
        Some(end),
        ts_init,
        Some(params),
    ))
}

fn build_trades_catalog_response(
    cmd: &RequestTrades,
    data: BatchView<TradeTick>,
    start: UnixNanos,
    end: UnixNanos,
    used_client_id: Option<ClientId>,
    ts_init: UnixNanos,
) -> DataResponse {
    let params = catalog_response_params(cmd.params.as_ref());
    DataResponse::Trades(TradesResponse::new(
        cmd.request_id,
        resolve_response_client_id(cmd.client_id, used_client_id),
        cmd.instrument_ids.clone(),
        data,
        Some(start),
        Some(end),
        ts_init,
        Some(params),
    ))
}

fn build_funding_rates_catalog_response(
    cmd: &RequestFundingRates,
    data: BatchView<FundingRateUpdate>,
    start: UnixNanos,
    end: UnixNanos,
    used_client_id: Option<ClientId>,
    ts_init: UnixNanos,
) -> anyhow::Result<DataResponse> {
    let params = catalog_response_params(cmd.params.as_ref());
    Ok(DataResponse::FundingRates(FundingRatesResponse::new(
        cmd.request_id,
        resolve_response_client_id(cmd.client_id, used_client_id),
        cmd.single_instrument_id()?,
        data,
        Some(start),
        Some(end),
        ts_init,
        Some(params),
    )))
}

fn build_bars_catalog_response(
    cmd: &RequestBars,
    data: BatchView<Bar>,
    start: UnixNanos,
    end: UnixNanos,
    used_client_id: Option<ClientId>,
    ts_init: UnixNanos,
) -> anyhow::Result<DataResponse> {
    let params = catalog_response_params(cmd.params.as_ref());
    Ok(DataResponse::Bars(BarsResponse::new(
        cmd.request_id,
        resolve_response_client_id(cmd.client_id, used_client_id),
        cmd.single_bar_type()?,
        data,
        Some(start),
        Some(end),
        ts_init,
        Some(params),
    )))
}

fn build_custom_data_catalog_response(
    cmd: &RequestCustomData,
    data: Vec<CustomData>,
    start: UnixNanos,
    end: UnixNanos,
    ts_init: UnixNanos,
) -> DataResponse {
    let params = catalog_response_params(cmd.params.as_ref());
    DataResponse::Data(CustomDataResponse::new(
        cmd.request_id,
        cmd.client_id,
        None,
        cmd.data_type.clone(),
        data,
        Some(start),
        Some(end),
        ts_init,
        Some(params),
    ))
}

fn build_book_deltas_catalog_response(
    cmd: &RequestBookDeltas,
    data: BatchView<OrderBookDelta>,
    start: UnixNanos,
    end: UnixNanos,
    used_client_id: Option<ClientId>,
    ts_init: UnixNanos,
) -> anyhow::Result<DataResponse> {
    let params = catalog_response_params(cmd.params.as_ref());
    Ok(DataResponse::BookDeltas(BookDeltasResponse::new(
        cmd.request_id,
        resolve_response_client_id(cmd.client_id, used_client_id),
        cmd.single_instrument_id()?,
        data,
        Some(start),
        Some(end),
        ts_init,
        Some(params),
    )))
}

fn build_book_depth_catalog_response(
    cmd: &RequestBookDepth,
    data: BatchView<OrderBookDepth>,
    start: UnixNanos,
    end: UnixNanos,
    used_client_id: Option<ClientId>,
    ts_init: UnixNanos,
) -> anyhow::Result<DataResponse> {
    let params = catalog_response_params(cmd.params.as_ref());
    Ok(DataResponse::BookDepth(BookDepthResponse::new(
        cmd.request_id,
        resolve_response_client_id(cmd.client_id, used_client_id),
        cmd.single_instrument_id()?,
        data,
        Some(start),
        Some(end),
        ts_init,
        Some(params),
    )))
}

fn catalog_response_params(existing: Option<&Params>) -> Params {
    let mut params = existing.map_or_default(|params| IndexMap::clone(params));
    params.insert(PARAM_UPDATE_CATALOG.to_string(), Value::Bool(false));
    Params::new(params)
}

fn custom_data_from_query_result(data: DataBatch) -> anyhow::Result<Vec<CustomData>> {
    CustomData::from_batch(data)
}

fn instrument_only_last(params: Option<&Params>) -> bool {
    params
        .and_then(|params| params.get_bool("only_last"))
        .unwrap_or(true)
}

fn latest_instruments(data: Vec<InstrumentAny>) -> Vec<InstrumentAny> {
    let mut instruments: AHashMap<_, InstrumentAny> = AHashMap::new();

    for instrument in data {
        let id = instrument.id();
        match instruments.get(&id) {
            Some(existing) if existing.ts_init() >= instrument.ts_init() => {}
            _ => {
                instruments.insert(id, instrument);
            }
        }
    }

    let mut data: Vec<_> = instruments.into_values().collect();
    data.sort_by_key(|instrument| instrument.id().to_string());
    data
}

fn instrument_response_venue(request_venue: Option<Venue>, data: &[InstrumentAny]) -> Venue {
    request_venue.unwrap_or_else(|| {
        data.iter()
            .map(Instrument::venue)
            .min_by_key(std::string::ToString::to_string)
            .unwrap_or_else(|| Venue::from(CATALOG_CLIENT_ID))
    })
}

fn resolve_response_client_id(
    request_client_id: Option<ClientId>,
    used_client_id: Option<ClientId>,
) -> ClientId {
    request_client_id
        .or(used_client_id)
        .unwrap_or_else(|| ClientId::new(CATALOG_CLIENT_ID))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nautilus_common::messages::data::RequestJoin;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::full(0, 3)]
    #[case::subrange(1, 2)]
    fn test_catalog_quote_response_uses_selected_batch_view(
        #[case] start: usize,
        #[case] end: usize,
    ) {
        let first = QuoteTick {
            ts_init: UnixNanos::from(11),
            ..Default::default()
        };

        let mut second = first;
        second.ts_init = UnixNanos::from(23);
        let mut third = first;
        third.ts_init = UnixNanos::from(37);
        let original = Arc::new(vec![first, second, third]);
        let result = quotes_from_query_result(DataBatch::Quote(BatchView::new(
            Arc::clone(&original),
            start..end,
        )))
        .unwrap();
        assert_eq!(result.as_ref(), &original[start..end]);
        assert_eq!(result.range(), start..end);
        assert!(Arc::ptr_eq(result.arc(), &original));
    }

    #[rstest]
    fn test_response_batches_preserves_narrowed_payloads(#[values(false, true)] empty: bool) {
        use nautilus_model::data::stubs::{stub_delta, stub_depth10};

        macro_rules! check {
            ($response:ident, $variant:ident, $batch:ident, $key:expr, $seed:expr) => {{
                let key = $key;
                let mut row = $seed;
                row.ts_init = UnixNanos::from(23);
                let mut before = row.clone();
                before.ts_init = UnixNanos::from(11);
                let mut after = row.clone();
                after.ts_init = UnixNanos::from(37);
                let backing = Arc::new(vec![before, row.clone(), after]);
                let end = if empty { 1 } else { 2 };
                let response = DataResponse::$variant($response::new(
                    UUID4::new(),
                    ClientId::from("SOURCE"),
                    key,
                    BatchView::new(Arc::clone(&backing), 1..end),
                    None,
                    None,
                    UnixNanos::from(41),
                    None,
                ));

                let batches = response_batches(&response).unwrap();

                assert_eq!(batches.len(), 1);
                assert_eq!(batches[0].0.as_deref(), Some(key.to_string().as_str()));
                let DataBatch::$batch(view) = &batches[0].1 else {
                    panic!("Unexpected batch {:?}", batches[0].1);
                };
                assert_eq!(view.range(), 1..end);
                assert!(Arc::ptr_eq(view.arc(), &backing));
                assert_eq!(
                    view.as_ref(),
                    if empty {
                        &[]
                    } else {
                        std::slice::from_ref(&row)
                    }
                );
            }};
        }

        let delta = stub_delta();
        let depth = stub_depth10();
        let quote = QuoteTick::default();
        let trade = TradeTick::default();
        let bar = Bar::default();

        let funding = FundingRateUpdate::new(
            quote.instrument_id,
            "0.001".parse().unwrap(),
            Some(60),
            Some(UnixNanos::from(47)),
            UnixNanos::from(17),
            UnixNanos::from(23),
        );

        check!(
            BookDeltasResponse,
            BookDeltas,
            BookDelta,
            delta.instrument_id,
            delta
        );
        check!(
            BookDepthResponse,
            BookDepth,
            BookDepth,
            depth.instrument_id,
            depth
        );
        check!(QuotesResponse, Quotes, Quote, quote.instrument_id, quote);
        check!(TradesResponse, Trades, Trade, trade.instrument_id, trade);
        check!(
            FundingRatesResponse,
            FundingRates,
            FundingRate,
            funding.instrument_id,
            funding
        );
        check!(BarsResponse, Bars, Bar, bar.bar_type, bar);
    }

    #[rstest]
    #[case::deltas(NautilusDataType::OrderBookDelta)]
    #[case::depth(NautilusDataType::OrderBookDepth)]
    #[case::quotes(NautilusDataType::QuoteTick)]
    #[case::trades(NautilusDataType::TradeTick)]
    #[case::bars(NautilusDataType::Bar)]
    #[case::funding(NautilusDataType::FundingRateUpdate)]
    fn test_request_contains_batch_uses_visible_requested_members(
        #[case] kind: NautilusDataType,
        #[values(false, true)] remapped: bool,
        #[values(false, true)] empty: bool,
    ) {
        use nautilus_model::data::stubs::{stub_delta, stub_depth10};

        let requested = InstrumentId::from("AUD/USD.SIM");

        let actual = if remapped {
            InstrumentId::from("GBP/USD.SIM")
        } else {
            requested
        };

        let requested_bar = format!("{requested}-1-MINUTE-LAST-EXTERNAL")
            .parse::<BarType>()
            .unwrap();
        let actual_bar = format!("{actual}-1-MINUTE-LAST-EXTERNAL")
            .parse::<BarType>()
            .unwrap();

        macro_rules! request {
            ($variant:ident, $request:ident, $id:expr $(, $depth:expr)?) => {
                RequestCommand::$variant($request::new(
                    $id, None, None, None, $($depth,)? None, UUID4::new(), UnixNanos::from(37), None,
                ))
            };
        }

        macro_rules! response {
            ($variant:ident, $response:ident, $key:expr, $row:expr) => {{
                let data = BatchView::new(Arc::new(vec![$row]), 0..usize::from(!empty));
                DataResponse::$variant($response::new(
                    UUID4::new(),
                    ClientId::from("SOURCE"),
                    $key,
                    data,
                    None,
                    None,
                    UnixNanos::from(41),
                    None,
                ))
            }};
        }

        let (request, response) = match kind {
            NautilusDataType::OrderBookDelta => {
                let row = OrderBookDelta {
                    instrument_id: actual,
                    ..stub_delta()
                };

                (
                    request!(BookDeltas, RequestBookDeltas, requested),
                    response!(BookDeltas, BookDeltasResponse, requested, row),
                )
            }
            NautilusDataType::OrderBookDepth => {
                let row = OrderBookDepth {
                    instrument_id: actual,
                    ..stub_depth10()
                };

                (
                    request!(BookDepth, RequestBookDepth, requested, None),
                    response!(BookDepth, BookDepthResponse, requested, row),
                )
            }
            NautilusDataType::QuoteTick => {
                let row = QuoteTick {
                    instrument_id: actual,
                    ..Default::default()
                };

                (
                    request!(Quotes, RequestQuotes, requested),
                    response!(Quotes, QuotesResponse, requested, row),
                )
            }
            NautilusDataType::TradeTick => {
                let row = TradeTick {
                    instrument_id: actual,
                    ..Default::default()
                };

                (
                    request!(Trades, RequestTrades, requested),
                    response!(Trades, TradesResponse, requested, row),
                )
            }
            NautilusDataType::Bar => {
                let row = Bar {
                    bar_type: actual_bar,
                    ..Default::default()
                };

                (
                    request!(Bars, RequestBars, requested_bar),
                    response!(Bars, BarsResponse, requested_bar, row),
                )
            }
            NautilusDataType::FundingRateUpdate => {
                let row = FundingRateUpdate::new(
                    actual,
                    "0.001".parse().unwrap(),
                    Some(60),
                    Some(UnixNanos::from(47)),
                    UnixNanos::from(17),
                    UnixNanos::from(23),
                );
                (
                    request!(FundingRates, RequestFundingRates, requested),
                    response!(FundingRates, FundingRatesResponse, requested, row),
                )
            }
            _ => panic!("unexpected data type"),
        };

        let batches = response_batches(&response).unwrap();
        let (identifier, batch) = &batches[0];

        assert_eq!(batches.len(), 1);
        assert_eq!(
            request_contains_batch(&request, identifier.as_deref(), batch),
            empty || !remapped,
        );
    }

    #[rstest]
    #[case::quotes(true)]
    #[case::trades(false)]
    fn test_response_batches_keep_expanded_parent_instruments(#[case] quotes: bool) {
        let requested = [
            InstrumentId::from("ES.FUT.GLBX"),
            InstrumentId::from("NQ.FUT.GLBX"),
        ];
        let first = InstrumentId::from("ESH24.GLBX");
        let second = InstrumentId::from("NQH24.GLBX");

        let mut response = if quotes {
            let rows = vec![
                QuoteTick {
                    instrument_id: first,
                    ..Default::default()
                },
                QuoteTick {
                    instrument_id: second,
                    ..Default::default()
                },
            ];
            DataResponse::Quotes(QuotesResponse::new(
                UUID4::new(),
                ClientId::from("SOURCE"),
                requested,
                rows,
                None,
                None,
                UnixNanos::from(3),
                None,
            ))
        } else {
            let rows = vec![
                TradeTick {
                    instrument_id: first,
                    ..Default::default()
                },
                TradeTick {
                    instrument_id: second,
                    ..Default::default()
                },
            ];
            DataResponse::Trades(TradesResponse::new(
                UUID4::new(),
                ClientId::from("SOURCE"),
                requested,
                rows,
                None,
                None,
                UnixNanos::from(3),
                None,
            ))
        };

        macro_rules! narrow {
            ($response:expr, $row:ident) => {{
                let mut rows = $response.data.to_vec();
                let hidden = $row {
                    instrument_id: InstrumentId::from("HIDDEN.GLBX"),
                    ..Default::default()
                };
                rows.insert(0, hidden);
                rows.push(hidden);
                $response.data = BatchView::new(Arc::new(rows), 1..3);
            }};
        }

        match &mut response {
            DataResponse::Quotes(r) => narrow!(r, QuoteTick),
            DataResponse::Trades(r) => narrow!(r, TradeTick),
            _ => unreachable!(),
        }

        let batches = response_batches(&response).unwrap();

        assert_eq!(batches.len(), 2);

        for ((identifier, batch), id) in batches.iter().zip([first, second]) {
            assert_eq!(identifier.as_deref(), Some(id.to_string().as_str()));

            match batch {
                DataBatch::Quote(rows) => assert_eq!(
                    &rows[..],
                    &[QuoteTick {
                        instrument_id: id,
                        ..Default::default()
                    }]
                ),
                DataBatch::Trade(rows) => assert_eq!(
                    &rows[..],
                    &[TradeTick {
                        instrument_id: id,
                        ..Default::default()
                    }]
                ),
                other => panic!("Unexpected batch {other:?}"),
            }
        }
    }

    #[rstest]
    fn test_build_empty_response_rejects_non_catalog_variant() {
        let request = RequestCommand::Join(RequestJoin::new(
            vec![UUID4::new()],
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ));

        let result = build_empty_response(
            &request,
            UnixNanos::from(1_u64),
            UnixNanos::from(2_u64),
            None,
            UnixNanos::from(3_u64),
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            "Cannot build empty catalog response for non-catalog-eligible request"
        );
    }
}
