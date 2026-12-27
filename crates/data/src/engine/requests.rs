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

use std::{cmp, str::FromStr};

use ahash::AHashSet;
use anyhow::Context;
use indexmap::IndexMap;
use jiff::{SignedDuration, tz::TimeZone};
use nautilus_common::messages::data::{
    DataResponse, PARAMS_CONTINUOUS_FUTURE_TRANSITIONS, RequestBars, RequestCommand, SubscribeBars,
};
use nautilus_core::{Params, UUID4, UnixNanos, datetime::get_timezone};
use nautilus_model::{
    data::BarType,
    enums::{AggregationSource, ContinuousFutureAdjustmentType, PriceType},
    identifiers::{ClientId, InstrumentId},
};
use rust_decimal::Decimal;
use serde_json::Value;

use super::{
    bar::{BarInput, ensure_historical_bar_source},
    time_range::TIME_RANGE_GENERATOR,
};

pub(super) const CONTINUOUS_FUTURE_PARENT_REQUEST_ID: &str = "continuous_future_parent_request_id";

const CONTINUOUS_FUTURE_ADJUSTMENT_MODE: &str = "continuous_future_adjustment_mode";
const LAST_POST_INSTRUMENT_ID: &str = "last_post_instrument_id";
const FIRST_PRE_INSTRUMENT_ID: &str = "first_pre_instrument_id";
const BAR_TYPES: &str = "bar_types";

#[derive(Clone, Debug)]
pub(super) struct RequestBarAggregation {
    pub(super) bar_types: Vec<BarType>,
    pub(super) update_subscriptions: bool,
    pub(super) disable_build_with_no_updates: bool,
    pub(super) skip_first_non_full_bar: Option<bool>,
    pub(super) time_zone: Option<TimeZone>,
    pub(super) time_bars_origin_offset: Option<SignedDuration>,
    pub(super) requested_ns: UnixNanos,
    /// The latest time the request history can reach, or `None` for the present.
    pub(super) end_ns: Option<UnixNanos>,
    /// Instruments with data missing at the end of the last window, which no client can fetch.
    pub(super) unfetched: AHashSet<InstrumentId>,
}

impl RequestBarAggregation {
    pub(super) const fn aggregator_request_id(&self, request_id: UUID4) -> Option<UUID4> {
        if self.update_subscriptions {
            None
        } else {
            Some(request_id)
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ContinuousFutureRequest {
    pub(super) primary_bar_type: BarType,
    pub(super) request_bar_aggregation: RequestBarAggregation,
    pub(super) transitions: Vec<ContinuousFutureTransition>,
    pub(super) adjustment_mode: ContinuousFutureAdjustmentType,
    source: ContinuousFutureSource,
    first_pre_instrument_id: Option<InstrumentId>,
    last_post_instrument_id: Option<InstrumentId>,
}

#[derive(Clone, Debug)]
pub(super) struct ContinuousFutureRequestState {
    pub(super) parent: RequestBars,
    pub(super) request: ContinuousFutureRequest,
    pub(super) start_ns: UnixNanos,
    pub(super) cursor_ns: UnixNanos,
    pub(super) end_ns: UnixNanos,
    pub(super) response_client_id: ClientId,
    pub(super) data_count: u64,
}

impl ContinuousFutureRequest {
    pub(super) fn first_segment_instrument_id(&self) -> InstrumentId {
        self.transitions[0].pre_instrument_id
    }

    pub(super) fn next_segment(
        &self,
        cursor_ns: u64,
        end_ns: u64,
    ) -> Option<ContinuousFutureSegment> {
        if cursor_ns > end_ns || self.transitions.is_empty() {
            return None;
        }

        for (index, row) in self.transitions.iter().enumerate() {
            if cursor_ns < row.transition_time_ns {
                return Some(ContinuousFutureSegment {
                    index,
                    instrument_id: row.pre_instrument_id,
                    start_ns: cursor_ns,
                    end_ns: cmp::min(end_ns, row.transition_time_ns - 1),
                });
            }
        }

        let row = self.transitions.last()?;
        Some(ContinuousFutureSegment {
            index: self.transitions.len(),
            instrument_id: row.post_instrument_id,
            start_ns: cursor_ns,
            end_ns,
        })
    }

    pub(super) fn adjustment_for_segment(&self, segment_index: usize) -> Decimal {
        let is_ratio = self.adjustment_mode.is_ratio();
        let is_backward = self.adjustment_mode.is_backward();
        let mut cumulative = if is_ratio {
            Decimal::ONE
        } else {
            Decimal::ZERO
        };

        let transition_start_index = self
            .first_pre_instrument_id
            .and_then(|instrument_id| {
                self.transitions
                    .iter()
                    .position(|row| row.pre_instrument_id == instrument_id)
            })
            .unwrap_or(0);
        let transition_stop_index = self
            .last_post_instrument_id
            .and_then(|instrument_id| {
                self.transitions
                    .iter()
                    .position(|row| row.post_instrument_id == instrument_id)
                    .map(|index| index + 1)
            })
            .unwrap_or(self.transitions.len());

        let clamped_segment_index = cmp::max(
            transition_start_index,
            cmp::min(segment_index, transition_stop_index),
        );
        let range: Box<dyn Iterator<Item = usize>> = if is_backward {
            Box::new(clamped_segment_index..transition_stop_index)
        } else {
            Box::new(transition_start_index..clamped_segment_index)
        };

        for index in range {
            let row = &self.transitions[index];

            if is_ratio {
                cumulative *= if is_backward {
                    row.post_price / row.pre_price
                } else {
                    row.pre_price / row.post_price
                };
            } else {
                cumulative += if is_backward {
                    row.post_price - row.pre_price
                } else {
                    row.pre_price - row.post_price
                };
            }
        }

        cumulative
    }

    pub(super) fn source_for_segment(
        &self,
        segment_instrument_id: InstrumentId,
    ) -> ContinuousFutureSource {
        match self.source {
            ContinuousFutureSource::Bars(bar_type) => ContinuousFutureSource::Bars(BarType::new(
                segment_instrument_id,
                bar_type.spec(),
                AggregationSource::External,
            )),
            source => source,
        }
    }

    pub(super) fn child_params(&self, parent_params: Option<&Params>, parent_id: UUID4) -> Params {
        let mut child_params = parent_params.map_or_default(|params| IndexMap::clone(params));
        child_params.shift_remove(PARAMS_CONTINUOUS_FUTURE_TRANSITIONS);
        child_params.shift_remove(CONTINUOUS_FUTURE_ADJUSTMENT_MODE);
        child_params.shift_remove(LAST_POST_INSTRUMENT_ID);
        child_params.shift_remove(FIRST_PRE_INSTRUMENT_ID);
        child_params.shift_remove(BAR_TYPES);

        // The parent consumes each segment as one response, so a segment must not fan out into
        // time-range windows.
        child_params.shift_remove(TIME_RANGE_GENERATOR);
        child_params.insert(
            CONTINUOUS_FUTURE_PARENT_REQUEST_ID.to_string(),
            Value::String(parent_id.to_string()),
        );
        Params::new(child_params)
    }
}

#[derive(Clone, Debug)]
pub(super) struct ContinuousFutureTransition {
    pub(super) transition_time_ns: u64,
    pub(super) pre_instrument_id: InstrumentId,
    pub(super) post_instrument_id: InstrumentId,
    pre_price: Decimal,
    post_price: Decimal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContinuousFutureSource {
    Bars(BarType),
    Trades,
    Quotes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ContinuousFutureSegment {
    pub(super) index: usize,
    pub(super) instrument_id: InstrumentId,
    pub(super) start_ns: u64,
    pub(super) end_ns: u64,
}

pub(super) fn request_params(req: &RequestCommand) -> Option<&Params> {
    match req {
        RequestCommand::Data(cmd) => cmd.params.as_ref(),
        RequestCommand::Instrument(cmd) => cmd.params.as_ref(),
        RequestCommand::Instruments(cmd) => cmd.params.as_ref(),
        RequestCommand::BookSnapshot(cmd) => cmd.params.as_ref(),
        RequestCommand::BookDeltas(cmd) => cmd.params.as_ref(),
        RequestCommand::BookDepth(cmd) => cmd.params.as_ref(),
        RequestCommand::Quotes(cmd) => cmd.params.as_ref(),
        RequestCommand::Trades(cmd) => cmd.params.as_ref(),
        RequestCommand::FundingRates(cmd) => cmd.params.as_ref(),
        RequestCommand::OptionChainReferencePrice(cmd) => cmd.params.as_ref(),
        RequestCommand::Bars(cmd) => cmd.params.as_ref(),
        RequestCommand::Join(cmd) => cmd.params.as_ref(),
    }
}

pub(super) fn response_params(resp: &DataResponse) -> Option<&Params> {
    match resp {
        DataResponse::Data(resp) => resp.params.as_ref(),
        DataResponse::Instrument(resp) => resp.params.as_ref(),
        DataResponse::Instruments(resp) => resp.params.as_ref(),
        DataResponse::Book(resp) => resp.params.as_ref(),
        DataResponse::BookDeltas(resp) => resp.params.as_ref(),
        DataResponse::BookDepth(resp) => resp.params.as_ref(),
        DataResponse::Quotes(resp) => resp.params.as_ref(),
        DataResponse::Trades(resp) => resp.params.as_ref(),
        DataResponse::FundingRates(resp) => resp.params.as_ref(),
        DataResponse::OptionChainReferencePrice(resp) => resp.params.as_ref(),
        DataResponse::Bars(resp) => resp.params.as_ref(),
    }
}

pub(super) fn request_bar_aggregation_from_params(
    params: Option<&Params>,
) -> anyhow::Result<Option<RequestBarAggregation>> {
    let Some(params) = params else {
        return Ok(None);
    };
    let Some(value) = params.get(BAR_TYPES) else {
        return Ok(None);
    };

    let values = value
        .as_array()
        .context("`bar_types` request parameter must be an array")?;
    let mut bar_types = Vec::with_capacity(values.len());
    for value in values {
        let raw = value
            .as_str()
            .context("`bar_types` request parameter must contain strings")?;
        bar_types
            .push(BarType::from_str(raw).context("failed to parse `bar_types` request parameter")?);
    }

    if bar_types.is_empty() {
        return Ok(None);
    }

    if let Some(bar_type) = bar_types
        .iter()
        .find(|bar_type| !bar_type.is_internally_aggregated())
    {
        anyhow::bail!("Cannot request aggregated bars: {bar_type} must be internally aggregated");
    }

    let mut unique_bar_types = Vec::with_capacity(bar_types.len());

    for bar_type in bar_types {
        ensure_historical_bar_source(bar_type)?;
        if !unique_bar_types.contains(&bar_type) {
            unique_bar_types.push(bar_type);
        }
    }

    let update_subscriptions = params.get_bool("update_subscriptions").unwrap_or(false);
    let skip_first_non_full_bar = params.get_bool("skip_first_non_full_bar");

    Ok(Some(RequestBarAggregation {
        bar_types: unique_bar_types,
        update_subscriptions,
        disable_build_with_no_updates: false,
        skip_first_non_full_bar,
        time_zone: time_zone_from_params(Some(params))?,
        time_bars_origin_offset: origin_offset_from_params(Some(params))?,
        requested_ns: UnixNanos::default(),
        end_ns: None,
        unfetched: AHashSet::new(),
    }))
}

pub(super) fn time_zone_from_params(params: Option<&Params>) -> anyhow::Result<Option<TimeZone>> {
    let Some(value) = params.and_then(|params| params.get("time_zone")) else {
        return Ok(None);
    };

    let name = value
        .as_str()
        .context("`time_zone` parameter must be a string")?;
    Ok(Some(get_timezone(name).with_context(|| {
        format!("invalid `time_zone` parameter {name:?}")
    })?))
}

pub(super) fn origin_offset_from_params(
    params: Option<&Params>,
) -> anyhow::Result<Option<SignedDuration>> {
    let Some(value) = params.and_then(|params| params.get("origin_offset")) else {
        return Ok(None);
    };

    let nanos = value.as_i64().context(
        "`origin_offset` parameter must be a signed 64-bit integer number of nanoseconds",
    )?;
    Ok(Some(SignedDuration::from_nanos(nanos)))
}

pub(super) fn validate_reference_bar_sources(
    targets: &[BarType],
    source: Option<BarType>,
) -> anyhow::Result<()> {
    let mut target_keys = AHashSet::new();

    for &target in targets {
        if !matches!(target.spec().price_type, PriceType::Mark | PriceType::Index) {
            continue;
        }

        let Some(source) = source else {
            anyhow::bail!(
                "Cannot request {target}: historical MARK and INDEX aggregation requires source bars"
            );
        };

        let key = target.standard();
        anyhow::ensure!(
            key != source && target_keys.insert(key),
            "Cannot aggregate {target}: {key} already has a source"
        );
        anyhow::ensure!(
            source_reaches_target(source, target, targets),
            "Cannot aggregate {target} from {source}: the specified source bar chain is disconnected",
        );
    }

    Ok(())
}

fn source_reaches_target(source: BarType, mut target: BarType, targets: &[BarType]) -> bool {
    for _ in targets {
        let BarInput::Bar(input) = BarInput::from(target) else {
            return false;
        };

        if input == source {
            return true;
        }

        let Some(parent) = targets.iter().find(|bar_type| bar_type.standard() == input) else {
            return false;
        };

        target = *parent;
    }

    false
}

pub(super) fn validate_bar_type_cycles(bar_types: &[BarType]) -> anyhow::Result<()> {
    let composites = || bar_types.iter().filter(|bar_type| bar_type.is_composite());

    for bar_type in composites() {
        let mut sources = AHashSet::from([bar_type.composite().standard()]);

        // Each pass follows the sources at least one bar type further
        for _ in bar_types {
            for candidate in composites() {
                if sources.contains(&candidate.standard()) {
                    sources.insert(candidate.composite().standard());
                }
            }
        }

        anyhow::ensure!(
            !sources.contains(&bar_type.standard()),
            "Cannot request {bar_type}: its source bar types form a circle",
        );
    }

    Ok(())
}

pub(super) fn remove_request_bar_aggregation_params(params: &mut IndexMap<String, Value>) {
    params.shift_remove(BAR_TYPES);
}

pub(super) fn has_continuous_future_params(params: Option<&Params>) -> bool {
    params.is_some_and(|params| params.contains_key(PARAMS_CONTINUOUS_FUTURE_TRANSITIONS))
}

pub(super) fn continuous_future_request_from_bars(
    request: &RequestBars,
) -> anyhow::Result<Option<ContinuousFutureRequest>> {
    let Some(params) = request.params.as_ref() else {
        return Ok(None);
    };

    if !params.contains_key(PARAMS_CONTINUOUS_FUTURE_TRANSITIONS) {
        return Ok(None);
    }

    let bar_types = continuous_future_bar_types(request, params)?;
    parse_continuous_future(bar_types, params).map(Some)
}

pub(super) fn continuous_future_subscription_from_bars(
    cmd: &SubscribeBars,
) -> anyhow::Result<Option<ContinuousFutureRequest>> {
    let Some(params) = cmd.params.as_ref() else {
        return Ok(None);
    };

    if !params.contains_key(PARAMS_CONTINUOUS_FUTURE_TRANSITIONS) {
        return Ok(None);
    }

    if params.contains_key(BAR_TYPES) {
        anyhow::bail!(
            "Continuous future bar subscriptions must not include `bar_types`; pass the chain in continuous_future_transitions instead"
        );
    }

    parse_continuous_future(vec![cmd.single_bar_type()?], params).map(Some)
}

fn parse_continuous_future(
    bar_types: Vec<BarType>,
    params: &Params,
) -> anyhow::Result<ContinuousFutureRequest> {
    let primary_bar_type = bar_types[0];
    if !primary_bar_type.is_internally_aggregated() {
        anyhow::bail!("Continuous future target {primary_bar_type} must be internally aggregated");
    }

    for &bar_type in &bar_types {
        ensure_historical_bar_source(bar_type)?;
    }

    validate_reference_bar_sources(&bar_types[1..], Some(primary_bar_type.standard()))?;
    validate_bar_type_cycles(&bar_types)?;

    let reference = primary_bar_type.composite();
    let source = if reference.is_externally_aggregated() {
        ContinuousFutureSource::Bars(reference)
    } else {
        match BarInput::from(reference) {
            BarInput::Quote => ContinuousFutureSource::Quotes,
            BarInput::Trade => ContinuousFutureSource::Trades,
            _ => anyhow::bail!(
                "Cannot aggregate continuous future {primary_bar_type}: MARK and INDEX require external source bars"
            ),
        }
    };

    let transitions_value = params
        .get(PARAMS_CONTINUOUS_FUTURE_TRANSITIONS)
        .context("missing `continuous_future_transitions`")?;
    let adjustment_mode = parse_adjustment_mode(params.get(CONTINUOUS_FUTURE_ADJUSTMENT_MODE))
        .with_context(|| {
            format!("Invalid continuous future adjustment mode for {primary_bar_type}")
        })?;
    let first_pre_instrument_id = parse_optional_chain_bound(
        params,
        FIRST_PRE_INSTRUMENT_ID,
        primary_bar_type.instrument_id(),
    )?;
    let last_post_instrument_id = parse_optional_chain_bound(
        params,
        LAST_POST_INSTRUMENT_ID,
        primary_bar_type.instrument_id(),
    )?;
    let transitions = parse_transitions(
        primary_bar_type,
        transitions_value,
        adjustment_mode.is_ratio(),
    )?;

    if transitions.is_empty() {
        anyhow::bail!("Continuous future transitions must not be empty");
    }

    if let Some(instrument_id) = first_pre_instrument_id
        && !transitions
            .iter()
            .any(|row| row.pre_instrument_id == instrument_id)
    {
        anyhow::bail!(
            "Continuous future first_pre_instrument_id {instrument_id} was not found in transitions"
        );
    }

    if let Some(instrument_id) = last_post_instrument_id
        && !transitions
            .iter()
            .any(|row| row.post_instrument_id == instrument_id)
    {
        anyhow::bail!(
            "Continuous future last_post_instrument_id {instrument_id} was not found in transitions"
        );
    }

    Ok(ContinuousFutureRequest {
        primary_bar_type,
        request_bar_aggregation: RequestBarAggregation {
            bar_types,
            update_subscriptions: false,
            // Roll gaps and weekends must not emit synthetic last-close bars (v1 parity)
            disable_build_with_no_updates: true,
            skip_first_non_full_bar: None,
            time_zone: time_zone_from_params(Some(params))?,
            time_bars_origin_offset: origin_offset_from_params(Some(params))?,
            requested_ns: UnixNanos::default(),
            end_ns: None,
            unfetched: AHashSet::new(),
        },
        transitions,
        adjustment_mode,
        source,
        first_pre_instrument_id,
        last_post_instrument_id,
    })
}

fn continuous_future_bar_types(
    request: &RequestBars,
    params: &Params,
) -> anyhow::Result<Vec<BarType>> {
    let Some(value) = params.get(BAR_TYPES) else {
        return Ok(vec![request.single_bar_type()?]);
    };

    let values = value
        .as_array()
        .context("`bar_types` request parameter must be an array")?;
    let mut bar_types = Vec::with_capacity(values.len());
    for value in values {
        let raw = value
            .as_str()
            .context("`bar_types` request parameter must contain strings")?;
        let bar_type =
            BarType::from_str(raw).context("failed to parse `bar_types` request parameter")?;

        if !bar_type.is_internally_aggregated() {
            anyhow::bail!(
                "Cannot request aggregated bars: {bar_type} must be internally aggregated"
            );
        }

        if !bar_types.contains(&bar_type) {
            bar_types.push(bar_type);
        }
    }

    if bar_types.is_empty() {
        anyhow::bail!("Continuous future `bar_types` request parameter must not be empty");
    }

    Ok(bar_types)
}

fn parse_adjustment_mode(value: Option<&Value>) -> anyhow::Result<ContinuousFutureAdjustmentType> {
    let Some(value) = value else {
        return Ok(ContinuousFutureAdjustmentType::default());
    };

    if let Some(raw) = value.as_str() {
        return ContinuousFutureAdjustmentType::from_str(raw)
            .with_context(|| format!("failed to parse `{CONTINUOUS_FUTURE_ADJUSTMENT_MODE}`"));
    }

    match value.as_u64() {
        Some(1) => Ok(ContinuousFutureAdjustmentType::BackwardSpread),
        Some(2) => Ok(ContinuousFutureAdjustmentType::ForwardSpread),
        Some(3) => Ok(ContinuousFutureAdjustmentType::BackwardRatio),
        Some(4) => Ok(ContinuousFutureAdjustmentType::ForwardRatio),
        _ => anyhow::bail!("failed to parse `{CONTINUOUS_FUTURE_ADJUSTMENT_MODE}`"),
    }
}

fn parse_optional_chain_bound(
    params: &Params,
    key: &str,
    target_instrument_id: InstrumentId,
) -> anyhow::Result<Option<InstrumentId>> {
    let Some(raw) = params.get_str(key) else {
        return Ok(None);
    };

    let instrument_id = InstrumentId::from_str(raw)
        .with_context(|| format!("Invalid continuous future {key} for {target_instrument_id}"))?;

    if instrument_id.venue != target_instrument_id.venue {
        anyhow::bail!(
            "Continuous future {key} venue mismatch for {target_instrument_id}: target venue {}, {key} venue {}",
            target_instrument_id.venue,
            instrument_id.venue,
        );
    }

    Ok(Some(instrument_id))
}

fn parse_transitions(
    target_bar_type: BarType,
    value: &Value,
    is_ratio: bool,
) -> anyhow::Result<Vec<ContinuousFutureTransition>> {
    let values = value
        .as_array()
        .context("Continuous future transitions must be an array")?;
    let target_venue = target_bar_type.instrument_id().venue;
    let mut transitions = Vec::with_capacity(values.len());
    let mut previous_transition_time_ns = None;
    let mut previous_post_instrument_id = None;

    for row_value in values {
        let row = row_value.as_object().with_context(|| {
            format!("Continuous future transition must be an object, was {row_value}")
        })?;
        let transition_time_ns = row
            .get("transition_time_ns")
            .and_then(Value::as_u64)
            .with_context(|| {
                format!("Invalid continuous future transition_time_ns, was {row_value}")
            })?;

        if let Some(previous) = previous_transition_time_ns
            && transition_time_ns <= previous
        {
            anyhow::bail!(
                "Continuous future transition times must be strictly increasing, was {value}"
            );
        }
        previous_transition_time_ns = Some(transition_time_ns);

        let pre_instrument_id =
            parse_transition_instrument_id(row.get("pre_instrument_id"), target_bar_type)?;
        let post_instrument_id =
            parse_transition_instrument_id(row.get("post_instrument_id"), target_bar_type)?;

        if pre_instrument_id.venue != target_venue || post_instrument_id.venue != target_venue {
            anyhow::bail!(
                "Continuous future segment venue mismatch for {target_bar_type}: target venue {target_venue}, segment venues pre={}, post={}",
                pre_instrument_id.venue,
                post_instrument_id.venue,
            );
        }

        if let Some(previous) = previous_post_instrument_id
            && pre_instrument_id != previous
        {
            anyhow::bail!(
                "Continuous future chain discontinuity for {target_bar_type}: previous post {previous} != current pre {pre_instrument_id}",
            );
        }
        previous_post_instrument_id = Some(post_instrument_id);

        let pre_price = parse_transition_price(row.get("pre_price"), row_value, "pre_price")?;
        let post_price = parse_transition_price(row.get("post_price"), row_value, "post_price")?;
        if is_ratio && (pre_price <= Decimal::ZERO || post_price <= Decimal::ZERO) {
            anyhow::bail!(
                "Continuous future ratio adjustment requires positive prices, was {row_value}"
            );
        }

        transitions.push(ContinuousFutureTransition {
            transition_time_ns,
            pre_instrument_id,
            post_instrument_id,
            pre_price,
            post_price,
        });
    }

    Ok(transitions)
}

fn parse_transition_instrument_id(
    value: Option<&Value>,
    target_bar_type: BarType,
) -> anyhow::Result<InstrumentId> {
    let raw = value.and_then(Value::as_str).with_context(|| {
        format!("Continuous future transition missing pre/post_instrument_id for {target_bar_type}")
    })?;
    InstrumentId::from_str(raw).with_context(|| {
        format!("Invalid continuous future transition instrument id for {target_bar_type}")
    })
}

fn parse_transition_price(
    value: Option<&Value>,
    row: &Value,
    key: &str,
) -> anyhow::Result<Decimal> {
    let value =
        value.with_context(|| format!("Continuous future transition missing {key}, was {row}"))?;
    let raw = value
        .as_str()
        .map_or_else(|| value.to_string(), ToString::to_string);
    Decimal::from_str(&raw)
        .with_context(|| format!("Invalid continuous future transition price, was {row}"))
}

#[cfg(test)]
mod tests {
    use nautilus_core::{Params, UnixNanos};
    use rstest::rstest;
    use serde_json::json;

    use super::*;

    fn request_with_params(params: Params) -> RequestBars {
        RequestBars::new(
            BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL"),
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            Some(params),
        )
    }

    fn transition_params(mode: &str) -> Params {
        serde_json::from_value(json!({
            "continuous_future_adjustment_mode": mode,
            "continuous_future_transitions": [
                {
                    "transition_time_ns": 10,
                    "pre_instrument_id": "ESH24.GLBX",
                    "post_instrument_id": "ESM24.GLBX",
                    "pre_price": "100.00",
                    "post_price": "110.00"
                },
                {
                    "transition_time_ns": 20,
                    "pre_instrument_id": "ESM24.GLBX",
                    "post_instrument_id": "ESU24.GLBX",
                    "pre_price": "120.00",
                    "post_price": "150.00"
                }
            ]
        }))
        .unwrap()
    }

    #[rstest]
    fn test_continuous_future_request_rejects_chain_discontinuity() {
        let params: Params = serde_json::from_value(json!({
            "continuous_future_transitions": [
                {
                    "transition_time_ns": 10,
                    "pre_instrument_id": "ESH24.GLBX",
                    "post_instrument_id": "ESM24.GLBX",
                    "pre_price": "100.00",
                    "post_price": "110.00"
                },
                {
                    "transition_time_ns": 20,
                    "pre_instrument_id": "ESZ24.GLBX",
                    "post_instrument_id": "ESU24.GLBX",
                    "pre_price": "120.00",
                    "post_price": "150.00"
                }
            ]
        }))
        .unwrap();

        let result = continuous_future_request_from_bars(&request_with_params(params));

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("chain discontinuity")
        );
    }

    #[rstest]
    fn test_continuous_future_request_rejects_unsorted_transition_times() {
        let params: Params = serde_json::from_value(json!({
            "continuous_future_transitions": [
                {
                    "transition_time_ns": 20,
                    "pre_instrument_id": "ESH24.GLBX",
                    "post_instrument_id": "ESM24.GLBX",
                    "pre_price": "100.00",
                    "post_price": "110.00"
                },
                {
                    "transition_time_ns": 10,
                    "pre_instrument_id": "ESM24.GLBX",
                    "post_instrument_id": "ESU24.GLBX",
                    "pre_price": "120.00",
                    "post_price": "150.00"
                }
            ]
        }))
        .unwrap();

        let result = continuous_future_request_from_bars(&request_with_params(params));

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("strictly increasing")
        );
    }

    #[rstest]
    fn test_continuous_future_request_rejects_empty_transitions() {
        let params: Params = serde_json::from_value(json!({
            "continuous_future_transitions": []
        }))
        .unwrap();

        let result = continuous_future_request_from_bars(&request_with_params(params));

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("must not be empty")
        );
    }

    #[rstest]
    #[case(
        json!({"pre_instrument_id": "ESH24"}),
        json!({}),
        "Invalid continuous future transition instrument id"
    )]
    #[case(
        json!({"transition_time_ns": null}),
        json!({}),
        "Invalid continuous future transition_time_ns"
    )]
    #[case(
        json!({"pre_price": "not-a-price"}),
        json!({}),
        "Invalid continuous future transition price"
    )]
    #[case(
        json!({"post_price": "0"}),
        json!({"continuous_future_adjustment_mode": "FORWARD_RATIO"}),
        "requires positive prices"
    )]
    #[case(
        json!({"pre_price": "0"}),
        json!({"continuous_future_adjustment_mode": "BACKWARD_RATIO"}),
        "requires positive prices"
    )]
    #[case(
        json!({}),
        json!({"last_post_instrument_id": "ESZ24.GLBX"}),
        "last_post_instrument_id"
    )]
    #[case(
        json!({}),
        json!({"first_pre_instrument_id": "ESZ24.GLBX"}),
        "first_pre_instrument_id"
    )]
    fn test_continuous_future_request_rejects_invalid_transition_metadata(
        #[case] transition_overrides: serde_json::Value,
        #[case] params_overrides: serde_json::Value,
        #[case] expected: &str,
    ) {
        let mut transition = json!({
            "transition_time_ns": 10,
            "pre_instrument_id": "ESH24.GLBX",
            "post_instrument_id": "ESM24.GLBX",
            "pre_price": "100.00",
            "post_price": "110.00"
        });
        let transition_row = transition.as_object_mut().unwrap();
        for (key, value) in transition_overrides.as_object().unwrap() {
            transition_row.insert(key.clone(), value.clone());
        }

        let mut params_value = json!({
            "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
            "continuous_future_transitions": [transition]
        });
        let params_row = params_value.as_object_mut().unwrap();
        for (key, value) in params_overrides.as_object().unwrap() {
            params_row.insert(key.clone(), value.clone());
        }
        let params: Params = serde_json::from_value(params_value).unwrap();

        let result = continuous_future_request_from_bars(&request_with_params(params));

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains(expected));
    }

    #[rstest]
    fn test_continuous_future_next_segment_selects_contract_ranges() {
        let request = continuous_future_request_from_bars(&request_with_params(transition_params(
            "BACKWARD_SPREAD",
        )))
        .unwrap()
        .unwrap();

        assert_eq!(
            request.next_segment(0, 25),
            Some(ContinuousFutureSegment {
                index: 0,
                instrument_id: InstrumentId::from("ESH24.GLBX"),
                start_ns: 0,
                end_ns: 9,
            })
        );
        assert_eq!(
            request.next_segment(10, 25),
            Some(ContinuousFutureSegment {
                index: 1,
                instrument_id: InstrumentId::from("ESM24.GLBX"),
                start_ns: 10,
                end_ns: 19,
            })
        );
        assert_eq!(
            request.next_segment(20, 25),
            Some(ContinuousFutureSegment {
                index: 2,
                instrument_id: InstrumentId::from("ESU24.GLBX"),
                start_ns: 20,
                end_ns: 25,
            })
        );
    }

    #[rstest]
    #[case("BACKWARD_SPREAD", 0, "40.00")]
    #[case("BACKWARD_SPREAD", 1, "30.00")]
    #[case("BACKWARD_SPREAD", 2, "0")]
    #[case("FORWARD_SPREAD", 0, "0")]
    #[case("FORWARD_SPREAD", 1, "-10.00")]
    #[case("FORWARD_SPREAD", 2, "-40.00")]
    fn test_continuous_future_adjustment_for_spread_modes(
        #[case] mode: &str,
        #[case] segment_index: usize,
        #[case] expected: &str,
    ) {
        let request =
            continuous_future_request_from_bars(&request_with_params(transition_params(mode)))
                .unwrap()
                .unwrap();

        assert_eq!(
            request.adjustment_for_segment(segment_index),
            Decimal::from_str(expected).unwrap()
        );
    }

    #[rstest]
    #[case(
        "BACKWARD_SPREAD",
        json!({"last_post_instrument_id": "ESM24.GLBX"}),
        0,
        "10.00"
    )]
    #[case(
        "BACKWARD_SPREAD",
        json!({"last_post_instrument_id": "ESM24.GLBX"}),
        1,
        "0"
    )]
    #[case(
        "FORWARD_SPREAD",
        json!({"first_pre_instrument_id": "ESM24.GLBX"}),
        1,
        "0"
    )]
    #[case(
        "FORWARD_SPREAD",
        json!({"first_pre_instrument_id": "ESM24.GLBX"}),
        2,
        "-30.00"
    )]
    fn test_continuous_future_adjustment_honors_chain_bounds(
        #[case] mode: &str,
        #[case] bound: serde_json::Value,
        #[case] segment_index: usize,
        #[case] expected: &str,
    ) {
        let mut params = IndexMap::clone(&transition_params(mode));
        for (key, value) in bound.as_object().unwrap() {
            params.insert(key.clone(), value.clone());
        }

        let request =
            continuous_future_request_from_bars(&request_with_params(Params::new(params)))
                .unwrap()
                .unwrap();

        assert_eq!(
            request.adjustment_for_segment(segment_index),
            Decimal::from_str(expected).unwrap()
        );
    }

    #[rstest]
    fn test_continuous_future_adjustment_for_backward_ratio() {
        let params: Params = serde_json::from_value(json!({
            "continuous_future_adjustment_mode": "BACKWARD_RATIO",
            "continuous_future_transitions": [
                {
                    "transition_time_ns": 10,
                    "pre_instrument_id": "ESH24.GLBX",
                    "post_instrument_id": "ESM24.GLBX",
                    "pre_price": "100.00",
                    "post_price": "200.00"
                },
                {
                    "transition_time_ns": 20,
                    "pre_instrument_id": "ESM24.GLBX",
                    "post_instrument_id": "ESU24.GLBX",
                    "pre_price": "50.00",
                    "post_price": "150.00"
                }
            ]
        }))
        .unwrap();
        let request = continuous_future_request_from_bars(&request_with_params(params))
            .unwrap()
            .unwrap();

        assert_eq!(request.adjustment_for_segment(0), Decimal::from(6));
        assert_eq!(request.adjustment_for_segment(1), Decimal::from(3));
        assert_eq!(request.adjustment_for_segment(2), Decimal::ONE);
    }

    #[rstest]
    #[case("LAST")]
    #[case("MARK")]
    #[case("INDEX")]
    fn test_continuous_future_source_for_external_reference_uses_segment_instrument(
        #[case] source: &str,
    ) {
        let mut params = IndexMap::clone(&transition_params("BACKWARD_SPREAD"));
        params.insert(
            "bar_types".to_string(),
            json!([
                format!("ES.GLBX-5-MINUTE-{source}-INTERNAL@1-MINUTE-EXTERNAL"),
                format!("ES.GLBX-10-MINUTE-{source}-INTERNAL@5-MINUTE-INTERNAL"),
            ]),
        );
        let request =
            continuous_future_request_from_bars(&request_with_params(Params::new(params)))
                .unwrap()
                .unwrap();

        assert_eq!(
            request.source_for_segment(InstrumentId::from("ESH24.GLBX")),
            ContinuousFutureSource::Bars(BarType::from(
                format!("ESH24.GLBX-1-MINUTE-{source}-EXTERNAL").as_str(),
            ))
        );
    }

    #[rstest]
    #[case("MARK")]
    #[case("INDEX")]
    fn test_continuous_future_rejects_raw_reference_updates(#[case] source: &str) {
        let target = format!("ES.GLBX-5-MINUTE-{source}-INTERNAL");
        let mut params = IndexMap::clone(&transition_params("BACKWARD_SPREAD"));
        params.insert("bar_types".to_string(), json!([&target]));
        let e = continuous_future_request_from_bars(&request_with_params(Params::new(params)))
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            format!(
                "Cannot request {target}: historical MARK and INDEX aggregation requires source bars"
            ),
        );
    }

    #[rstest]
    #[case::wrong_price("ES.GLBX-5-MINUTE-LAST-INTERNAL")]
    #[case::wrong_interval("ES.GLBX-2-MINUTE-INDEX-INTERNAL@1-MINUTE-EXTERNAL")]
    fn test_continuous_future_rejects_disconnected_index_bar(#[case] primary: &str) {
        let downstream = "ES.GLBX-10-MINUTE-INDEX-INTERNAL@5-MINUTE-INTERNAL";
        let mut params = IndexMap::clone(&transition_params("BACKWARD_SPREAD"));
        params.insert("bar_types".to_string(), json!([primary, downstream]));
        let e = continuous_future_request_from_bars(&request_with_params(Params::new(params)))
            .unwrap_err();
        let source = BarType::from(primary).standard();
        assert_eq!(
            e.to_string(),
            format!(
                "Cannot aggregate {downstream} from {source}: the specified source bar chain is disconnected"
            ),
        );
    }

    #[rstest]
    fn test_continuous_future_rejects_circular_bar_types() {
        let primary = "ES.GLBX-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL";
        let first = "ES.GLBX-10-MINUTE-LAST-INTERNAL@15-MINUTE-INTERNAL";
        let second = "ES.GLBX-15-MINUTE-LAST-INTERNAL@10-MINUTE-INTERNAL";
        let mut params = IndexMap::clone(&transition_params("BACKWARD_SPREAD"));
        params.insert("bar_types".to_string(), json!([primary, first, second]));
        let e = continuous_future_request_from_bars(&request_with_params(Params::new(params)))
            .unwrap_err();

        assert_eq!(
            e.to_string(),
            format!("Cannot request {first}: its source bar types form a circle"),
        );
    }

    #[rstest]
    fn test_continuous_future_rejects_duplicate_reference_bar_key() {
        let primary = "ES.GLBX-5-MINUTE-INDEX-INTERNAL@1-MINUTE-EXTERNAL";
        let downstream = "ES.GLBX-5-MINUTE-INDEX-INTERNAL@5-MINUTE-INTERNAL";
        let mut params = IndexMap::clone(&transition_params("BACKWARD_SPREAD"));
        params.insert("bar_types".to_string(), json!([primary, downstream]));
        let e = continuous_future_request_from_bars(&request_with_params(Params::new(params)))
            .unwrap_err();

        assert_eq!(
            e.to_string(),
            format!(
                "Cannot aggregate {downstream}: ES.GLBX-5-MINUTE-INDEX-INTERNAL already has a source"
            ),
        );
    }

    #[rstest]
    fn test_continuous_future_source_for_bid_target_uses_quotes() {
        let params: Params = serde_json::from_value(json!({
            "bar_types": ["ES.GLBX-1-TICK-BID-INTERNAL"],
            "continuous_future_transitions": [
                {
                    "transition_time_ns": 10,
                    "pre_instrument_id": "ESH24.GLBX",
                    "post_instrument_id": "ESM24.GLBX",
                    "pre_price": "100.00",
                    "post_price": "110.00"
                }
            ]
        }))
        .unwrap();
        let request = continuous_future_request_from_bars(&request_with_params(params))
            .unwrap()
            .unwrap();

        assert_eq!(
            request.source_for_segment(InstrumentId::from("ESH24.GLBX")),
            ContinuousFutureSource::Quotes
        );
    }
}
