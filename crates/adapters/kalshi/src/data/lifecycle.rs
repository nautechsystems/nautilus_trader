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
    sync::{Mutex, MutexGuard},
};

use anyhow::Context;
use nautilus_common::{live::sender::EventSender, messages::DataEvent};
use nautilus_core::{Params, UnixNanos, datetime::try_datetime_to_unix_nanos};
use nautilus_model::{
    data::{Data, InstrumentClose, InstrumentStatus},
    enums::MarketStatusAction,
    identifiers::InstrumentId,
    instruments::{BinaryOption, InstrumentAny},
};
use serde_json::{Map, Value};
use ustr::Ustr;

use crate::{
    common::enums::{MarketLifecycleEvent, MarketStatus},
    execution::settlement,
    http::{
        models::{DecimalNumber, Event, Field, Market},
        parse::{parse_instrument, parse_instrument_close},
    },
    providers::validate_selection,
    websocket::messages::KalshiDataMessage,
};

#[derive(Debug, Default)]
pub(super) struct LifecycleTracker {
    state: Mutex<State>,
}

impl LifecycleTracker {
    pub(super) fn begin_read(&self) -> ReadStamp {
        let mut state = self.state.lock().expect("lifecycle lock is not poisoned");
        state.serial += 1;

        ReadStamp {
            epoch: state.epoch,
            serial: state.serial,
        }
    }

    pub(super) fn clear(&self) {
        let mut state = self.state.lock().expect("lifecycle lock is not poisoned");
        state.epoch += 1;
        state.entries.clear();
    }

    pub(super) fn subscribe(
        &self,
        id: InstrumentId,
        close: bool,
        subscribe: bool,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
        now: UnixNanos,
    ) -> anyhow::Result<()> {
        let mut state = self.state.lock().expect("lifecycle lock is not poisoned");
        let entry = state.entries.entry(id).or_default();
        let count = if close {
            &mut entry.close_demand
        } else {
            &mut entry.status_demand
        };

        if subscribe {
            *count = count
                .checked_add(1)
                .context("subscription reference count overflow")?;
        } else {
            *count = count.saturating_sub(1);
        }

        if *count == 0 {
            if close {
                entry.close_sent = false;
            } else {
                entry.status_sent = None;
            }
        }

        let context = context.lock().expect("context lock is not poisoned");
        if let Some(instrument) = context.get(&id) {
            let (market, _) = metadata(instrument)?;
            entry.emit(&market, id, instrument.ts_event, now, sender)?;
        }

        Ok(())
    }

    pub(super) fn apply(
        &self,
        instrument: BinaryOption,
        stamp: ReadStamp,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        self.apply_snapshot(instrument, stamp, false, context, sender)
    }

    pub(super) fn apply_settlement(
        &self,
        instrument: BinaryOption,
        stamp: ReadStamp,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        self.apply_snapshot(instrument, stamp, true, context, sender)
    }

    fn apply_snapshot(
        &self,
        instrument: BinaryOption,
        stamp: ReadStamp,
        settlement_only: bool,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        let snapshot = Snapshot::parse(instrument)?;
        let mut state = self.state.lock().expect("lifecycle lock is not poisoned");
        state.apply(snapshot, stamp, settlement_only, context, sender)
    }

    pub(super) fn apply_batch(
        &self,
        instruments: Vec<BinaryOption>,
        mut failures: Vec<String>,
        stamp: ReadStamp,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        let parsed: Vec<_> = instruments
            .into_iter()
            .map(|instrument| (instrument.id, Snapshot::parse(instrument)))
            .collect();

        let mut state = self.state.lock().expect("lifecycle lock is not poisoned");
        let mut trial = state.clone();
        let mut context = context.lock().expect("context lock is not poisoned");
        let trial_context = Mutex::new(context.clone());
        let (trial_sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let trial_sender = trial_sender.into();

        let mut closes = Vec::new();

        for (id, snapshot) in parsed {
            let accepted = snapshot.and_then(|snapshot| {
                trial.apply(snapshot, stamp, false, &trial_context, &trial_sender)?;
                ensure_fresh(&trial_context, id)
            });

            if let Err(e) = accepted {
                failures.push(format!("{id} ({e})"));
            } else if let Some(close) = trial.entries.get(&id).and_then(|entry| entry.close) {
                closes.push(close);
            }
        }

        let pending = std::iter::from_fn(|| events.try_recv().ok()).map(|event| match event {
            DataEvent::Data(data) => data,
            _ => unreachable!("lifecycle only emits data"),
        });

        // Keep execution evidence stable between validating the closes and sending the first event.
        settlement::with_close_publisher(sender, |publisher| {
            for close in closes {
                if let Err(e) = publisher.validate(close) {
                    failures.push(format!("{} ({e})", close.instrument_id));
                }
            }

            anyhow::ensure!(
                failures.is_empty(),
                "failed to load Kalshi markets: {}",
                failures.join(", ")
            );
            trial.publish_batch(pending, sender, publisher)
        })?;

        *context = trial_context
            .into_inner()
            .expect("context lock is not poisoned");
        *state = trial;
        Ok(())
    }

    pub(super) fn response_guard<'a, 'b>(
        &'a self,
        instruments: impl IntoIterator<Item = &'b mut BinaryOption>,
        params: Option<&Params>,
    ) -> anyhow::Result<MutexGuard<'a, State>> {
        let state = self.state.lock().expect("lifecycle lock is not poisoned");

        for instrument in instruments {
            let mut incoming = definition(instrument)?;
            let entry = state
                .entries
                .get(&instrument.id)
                .context("REST instrument response contradicts newer lifecycle metadata")?;
            let current = entry
                .definition
                .as_ref()
                .context("REST instrument response contradicts newer lifecycle metadata")?;

            let replay = entry
                .settlement_source
                .as_ref()
                .is_some_and(|(_, fingerprint)| settlement_source_matches(fingerprint, &incoming));

            if !replay
                && current.fingerprint == incoming
                && market_update_time(&current.instrument) == market_update_time(instrument)
            {
                continue;
            }

            preserve_result(&current.fingerprint, &mut incoming["info"]["market"]);
            anyhow::ensure!(
                replay || current.fingerprint == incoming,
                "REST instrument response contradicts newer lifecycle metadata"
            );

            if let Some(params) = params {
                let (market, event) = metadata(&current.instrument)?;
                validate_selection(params, &market, &event)?;
            }

            *instrument = current.instrument.clone();
        }

        Ok(state)
    }

    pub(super) fn observe(
        &self,
        id: InstrumentId,
        data: &KalshiDataMessage,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
        now: UnixNanos,
    ) -> anyhow::Result<()> {
        let Some(millis) = data.sending_ts_ms else {
            return Ok(());
        };

        let timestamp = millis
            .checked_mul(1_000_000)
            .context("lifecycle timestamp overflow")?;
        let timestamp = UnixNanos::from(timestamp);
        let mut state = self.state.lock().expect("lifecycle lock is not poisoned");
        let serial = state.serial;
        let entry = state.entries.entry(id).or_default();
        if entry.close.is_some()
            || entry.version.is_some_and(|time| timestamp < time)
            || entry.overlay.values().any(|(time, _)| timestamp < *time)
        {
            return Ok(());
        }

        let mut context = context.lock().expect("context lock is not poisoned");

        let Some(instrument) = context.get(&id).cloned() else {
            return Ok(());
        };

        let (mut market, event) = metadata(&instrument)?;
        let mut patch = Map::new();
        let kind = data.msg["event_type"]
            .as_str()
            .context("lifecycle event type is missing")?;

        let status = status_update(kind, data.msg.get("is_deactivated"), &market.status);

        if let Some(status) = status {
            patch.insert("status".into(), serde_json::to_value(status)?);
        }

        for (wire, field) in [("open_ts", "open_time"), ("close_ts", "close_time")] {
            if let Some(value) = data.msg.get(wire) {
                let seconds = value.as_i64().context("invalid lifecycle time")?;
                patch.insert(
                    field.into(),
                    serde_json::to_value(jiff::Timestamp::from_second(seconds)?)?,
                );
            }
        }

        for field in [
            "price_ranges",
            "price_level_structure",
            "yes_sub_title",
            "result",
        ] {
            if let Some(value) = data.msg.get(field) {
                patch.insert(field.into(), value.clone());
            }
        }

        let mut value = serde_json::to_value(&market)?;
        for (field, update) in &patch {
            value[field] = update.clone();
        }

        market = serde_json::from_value(value)?;
        let mut instrument = rebuild(&instrument, &market, &event)?;
        instrument.ts_event = timestamp;
        instrument.ts_init = now;
        entry.commit(instrument, &market, &event, &mut context, sender)?;
        if !patch.is_empty() {
            entry.observed_serial = serial;
        }

        for (field, value) in patch {
            entry.overlay.insert(field, (timestamp, value));
        }

        Ok(())
    }

    pub(super) fn tick(
        &self,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
        now: UnixNanos,
        is_current: impl Fn(InstrumentId) -> bool,
    ) -> anyhow::Result<()> {
        let mut state = self.state.lock().expect("lifecycle lock is not poisoned");
        let context = context.lock().expect("context lock is not poisoned");

        for (id, entry) in &mut state.entries {
            if (entry.status_demand > 0 || entry.close_demand > 0)
                && let Some(instrument) = context.get(id)
            {
                if is_current(*id) {
                    let (market, _) = metadata(instrument)?;
                    entry.emit_status(&market, *id, instrument.ts_event, now, sender)?;
                }

                entry.emit_close(now, sender)?;
            }
        }

        Ok(())
    }
}

fn settlement_field(field: &str) -> bool {
    matches!(field, "status" | "result")
}

fn status_update(
    kind: &str,
    paused: Option<&Value>,
    current: &MarketStatus,
) -> Option<MarketStatus> {
    match (kind.parse::<MarketLifecycleEvent>().ok(), paused, current) {
        (Some(MarketLifecycleEvent::Created), _, _) => Some(MarketStatus::Initialized),
        (Some(MarketLifecycleEvent::Activated), _, _) => Some(MarketStatus::Active),
        (
            Some(MarketLifecycleEvent::Deactivated),
            Some(Value::Bool(paused)),
            MarketStatus::Active | MarketStatus::Inactive,
        ) => Some(if *paused {
            MarketStatus::Inactive
        } else {
            MarketStatus::Active
        }),
        (Some(MarketLifecycleEvent::Deactivated), Some(_), _) => None,
        (Some(MarketLifecycleEvent::Deactivated), None, _) => Some(MarketStatus::Inactive),
        (Some(MarketLifecycleEvent::Determined), _, _) => Some(MarketStatus::Determined),
        (
            Some(MarketLifecycleEvent::Settled),
            _,
            status @ (MarketStatus::Determined | MarketStatus::Disputed | MarketStatus::Amended),
        ) => Some(status.clone()),
        (Some(MarketLifecycleEvent::Settled), _, _) => Some(MarketStatus::Closed),
        _ => None,
    }
}

pub(super) fn ensure_fresh(
    context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
    id: InstrumentId,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        context
            .lock()
            .expect("context lock is not poisoned")
            .contains_key(&id),
        "fresh instrument metadata is unavailable during recovery"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ReadStamp {
    epoch: u64,
    serial: u64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct State {
    epoch: u64,
    serial: u64,
    entries: HashMap<InstrumentId, Entry>,
}

impl State {
    fn apply(
        &mut self,
        snapshot: Snapshot,
        stamp: ReadStamp,
        settlement_only: bool,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        if stamp.epoch != self.epoch {
            return Ok(());
        }

        let observed_serial = self.serial;
        let entry = self.entries.entry(snapshot.instrument.id).or_default();
        let was_finalized = entry.close.is_some();
        entry.apply(snapshot, stamp.serial, settlement_only, context, sender)?;
        if !was_finalized && entry.close.is_some() {
            entry.observed_serial = observed_serial;
        }

        Ok(())
    }

    fn publish_batch(
        &mut self,
        pending: impl Iterator<Item = Data>,
        sender: &EventSender<DataEvent>,
        publisher: &mut settlement::ClosePublisher<'_>,
    ) -> anyhow::Result<()> {
        for data in pending {
            let id = data.instrument_id();

            if let Data::InstrumentClose(close) = data {
                let sent = publisher
                    .publish(close)
                    .map_err(|e| anyhow::anyhow!("failed to publish Kalshi market {id}: {e}"))?;
                self.entries.get_mut(&id).expect("tracked close").close_sent = sent;
            } else {
                sender.send(DataEvent::Data(data)).map_err(|_| {
                    anyhow::anyhow!(
                        "failed to publish Kalshi market {id}: instrument event receiver closed"
                    )
                })?;
            }
        }

        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
struct Entry {
    serial: u64,
    observed_serial: u64,
    version: Option<UnixNanos>,
    overlay: HashMap<String, (UnixNanos, Value)>,
    definition: Option<Definition>,
    close: Option<InstrumentClose>,
    settlement_source: Option<(Option<UnixNanos>, Value)>,
    status_demand: usize,
    close_demand: usize,
    status_sent: Option<(MarketStatusAction, Option<Ustr>)>,
    close_sent: bool,
}

#[derive(Clone, Debug)]
struct Definition {
    instrument: BinaryOption,
    fingerprint: Value,
}

#[derive(Debug)]
struct Snapshot {
    instrument: BinaryOption,
    market: Market,
    event: Event,
    version: Option<UnixNanos>,
    close: Option<InstrumentClose>,
    fingerprint: Value,
}

impl Snapshot {
    fn parse(instrument: BinaryOption) -> anyhow::Result<Self> {
        let (market, event) = metadata(&instrument)?;
        let version = match market.updated_time {
            Field::Value(time) => Some(try_datetime_to_unix_nanos(time)?),
            _ => None,
        };

        let close = parse_instrument_close(&market, &event, instrument.ts_init)?;
        let fingerprint = definition(&instrument)?;
        Ok(Self {
            instrument,
            market,
            event,
            version,
            close,
            fingerprint,
        })
    }
}

impl Entry {
    fn apply(
        &mut self,
        mut snapshot: Snapshot,
        serial: u64,
        settlement_only: bool,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        let first_close = snapshot.close.is_some() && self.close.is_none();

        let source_replay =
            self.settlement_source
                .as_ref()
                .is_some_and(|(version, fingerprint)| {
                    *version == snapshot.version
                        && settlement_source_matches(fingerprint, &snapshot.fingerprint)
                });

        if self.replays_settlement(&mut snapshot, source_replay)? {
            self.restore(context, sender)?;

            if !source_replay {
                self.serial = self.serial.max(serial);
            }

            return Ok(());
        }

        if !settlement_only && self.accepts_metadata(&snapshot, serial, first_close)? {
            return self.apply_metadata(snapshot, serial, context, sender);
        }

        if first_close {
            self.apply_settlement(snapshot, serial, settlement_only, context, sender)?;
        }

        Ok(())
    }

    fn accepts_metadata(
        &self,
        snapshot: &Snapshot,
        serial: u64,
        first_close: bool,
    ) -> anyhow::Result<bool> {
        if self.market_is_older(snapshot.version, serial)
            || !self.accepts_revisions(&snapshot.fingerprint, serial, first_close)?
        {
            return Ok(false);
        }

        if snapshot.version.is_none() && self.unversioned_conflicts(&snapshot.fingerprint) {
            anyhow::ensure!(
                first_close,
                "cannot order contradictory unversioned REST metadata after lifecycle evidence"
            );
            return Ok(false);
        }

        Ok(snapshot.close.is_some() || self.close.is_none())
    }

    fn replays_settlement(
        &self,
        snapshot: &mut Snapshot,
        source_replay: bool,
    ) -> anyhow::Result<bool> {
        let (Some(previous), Some(current)) = (self.close, snapshot.close) else {
            return Ok(false);
        };

        anyhow::ensure!(
            same_close(previous, current),
            "conflicting final settlement evidence"
        );

        if source_replay {
            return Ok(true);
        }

        let Some(accepted) = &self.definition else {
            return Ok(false);
        };

        preserve_result(
            &accepted.fingerprint,
            &mut snapshot.fingerprint["info"]["market"],
        );
        Ok(snapshot.version.is_none() && snapshot.fingerprint == accepted.fingerprint)
    }

    fn apply_metadata(
        &mut self,
        snapshot: Snapshot,
        serial: u64,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        let Snapshot {
            instrument,
            market,
            event,
            version,
            close,
            fingerprint,
        } = snapshot;

        let retain = |field: &str, timestamp: UnixNanos| {
            !(close.is_some() && settlement_field(field))
                && version.is_none_or(|time| time <= timestamp)
        };

        let mut value = serde_json::to_value(&market)?;

        for (field, (timestamp, update)) in &self.overlay {
            if retain(field, *timestamp) {
                value[field] = update.clone();
            }
        }

        if let Some(current) = &self.definition {
            preserve_result(&current.fingerprint, &mut value);
        }

        let market = serde_json::from_value(value)?;
        let mut instrument = rebuild(&instrument, &market, &event)?;
        for (timestamp, _) in self.overlay.values() {
            instrument.ts_event = instrument.ts_event.max(*timestamp);
        }

        if let Some(current) = &self.definition {
            instrument.ts_init = instrument.ts_init.max(current.instrument.ts_init);
        }

        let first_close = close.is_some() && self.close.is_none();
        self.publish(instrument, &market, &event, context, sender)?;

        if first_close
            && self
                .definition
                .as_ref()
                .is_some_and(|current| current.fingerprint != fingerprint)
        {
            self.settlement_source = Some((version, fingerprint));
        }

        self.serial = self.serial.max(serial);
        self.version = version.or(self.version);
        self.overlay
            .retain(|field, (timestamp, _)| retain(field, *timestamp));
        Ok(())
    }

    fn market_is_older(&self, version: Option<UnixNanos>, serial: u64) -> bool {
        (version.is_none() && serial <= self.observed_serial)
            || version
                .zip(self.version)
                .map_or(serial < self.serial, |(incoming, current)| {
                    (incoming, serial) < (current, self.serial)
                })
    }

    fn unversioned_conflicts(&self, incoming: &Value) -> bool {
        (self.version.is_some()
            && self
                .definition
                .as_ref()
                .is_some_and(|previous| previous.fingerprint != *incoming))
            || self
                .overlay
                .iter()
                .any(|(field, (_, update))| incoming["info"]["market"][field] != *update)
    }

    fn accepts_revisions(
        &self,
        incoming: &Value,
        serial: u64,
        first_close: bool,
    ) -> anyhow::Result<bool> {
        if let Some(previous) = &self.definition {
            for record in ["event", "series"] {
                let previous = &previous.fingerprint["info"][record];
                let incoming = &incoming["info"][record];

                if !accepts_revision(
                    record,
                    previous,
                    incoming,
                    serial < self.serial,
                    first_close,
                )? {
                    return Ok(false);
                }
            }
        }

        Ok(true)
    }

    fn restore(
        &mut self,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        let Some(current) = &self.definition else {
            return Ok(());
        };

        let mut context = context.lock().expect("context lock is not poisoned");
        if !context.contains_key(&current.instrument.id) {
            let instrument = current.instrument.clone();
            let (market, event) = metadata(&instrument)?;
            self.commit(instrument, &market, &event, &mut context, sender)?;
        }

        Ok(())
    }

    fn apply_settlement(
        &mut self,
        snapshot: Snapshot,
        serial: u64,
        settlement_only: bool,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        let record_source = !settlement_only
            || snapshot.version.is_none()
            || !self
                .accepts_metadata(&snapshot, serial, true)
                .unwrap_or(false);
        let current = &self
            .definition
            .as_ref()
            .context("missing instrument metadata for settlement")?
            .instrument;
        let (mut market, event) = metadata(current)?;
        let finalized = snapshot.market;
        market.status = finalized.status;
        market.result = finalized.result;
        market.settlement_value_dollars = finalized.settlement_value_dollars;
        market.settlement_floor_dollars = finalized.settlement_floor_dollars;
        market.settlement_ts = finalized.settlement_ts;
        let mut instrument = rebuild(current, &market, &event)?;
        instrument.ts_init = current.ts_init.max(snapshot.instrument.ts_init);
        instrument.ts_event = current.ts_event.max(instrument.ts_event);
        self.publish(instrument, &market, &event, context, sender)?;
        self.settlement_source = record_source.then_some((snapshot.version, snapshot.fingerprint));
        self.serial = self.serial.max(serial);
        self.overlay.retain(|field, _| !settlement_field(field));
        Ok(())
    }

    fn publish(
        &mut self,
        instrument: BinaryOption,
        market: &Market,
        event: &Event,
        context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        let mut context = context.lock().expect("context lock is not poisoned");
        self.commit(instrument, market, event, &mut context, sender)
    }

    fn commit(
        &mut self,
        instrument: BinaryOption,
        market: &Market,
        event: &Event,
        context: &mut HashMap<InstrumentId, BinaryOption>,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        let close = parse_instrument_close(market, event, instrument.ts_init)?;
        let definition = definition(&instrument)?;
        if self
            .definition
            .as_ref()
            .is_none_or(|previous| previous.fingerprint != definition)
            || !context.contains_key(&instrument.id)
        {
            let data = InstrumentAny::BinaryOption(instrument.clone()).into();
            sender
                .send(DataEvent::Data(data))
                .map_err(|_| anyhow::anyhow!("instrument event receiver closed"))?;
        }

        self.definition = Some(Definition {
            instrument: instrument.clone(),
            fingerprint: definition,
        });

        self.close = close.or(self.close);
        self.emit(
            market,
            instrument.id,
            instrument.ts_event,
            instrument.ts_init,
            sender,
        )?;
        context.insert(instrument.id, instrument);
        Ok(())
    }

    fn emit(
        &mut self,
        market: &Market,
        id: InstrumentId,
        timestamp: UnixNanos,
        now: UnixNanos,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        self.emit_status(market, id, timestamp, now, sender)?;
        self.emit_close(now, sender)
    }

    fn emit_status(
        &mut self,
        market: &Market,
        id: InstrumentId,
        timestamp: UnixNanos,
        now: UnixNanos,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        let status = status(market, id, timestamp, now)?;

        let key = (status.action, status.reason);
        if self.status_demand > 0 && self.status_sent.as_ref() != Some(&key) {
            sender
                .send(DataEvent::Data(Data::InstrumentStatus(status)))
                .map_err(|_| anyhow::anyhow!("status event receiver closed"))?;
            self.status_sent = Some(key);
        }

        Ok(())
    }

    fn emit_close(
        &mut self,
        now: UnixNanos,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        if self.close_demand > 0
            && !self.close_sent
            && let Some(mut close) = self.close
        {
            close.ts_init = now;
            self.close_sent = settlement::publish_close(sender, close)?;
        }

        Ok(())
    }
}

fn settlement_source_matches(source: &Value, incoming: &Value) -> bool {
    if source == incoming {
        return true;
    }

    let mut normalized = incoming.clone();
    preserve_result(source, &mut normalized["info"]["market"]);
    *source == normalized
}

fn preserve_result(accepted: &Value, market: &mut Value) {
    let accepted = &accepted["info"]["market"];
    let result = &accepted["result"];
    if accepted["status"] == "finalized"
        && market["status"] == "finalized"
        && result.as_str().is_some_and(|result| !result.is_empty())
    {
        market["result"] = result.clone();
    }
}

fn accepts_revision(
    record: &str,
    previous: &Value,
    incoming: &Value,
    older_read: bool,
    first_close: bool,
) -> anyhow::Result<bool> {
    let current_read = !older_read || previous == incoming;

    let Some(previous_version) = previous["last_updated_ts"].as_str() else {
        return Ok(current_read);
    };

    let Some(incoming_version) = incoming["last_updated_ts"].as_str() else {
        anyhow::ensure!(
            older_read || first_close,
            "{record} revision is unavailable after versioned {record} metadata"
        );
        return Ok(false);
    };

    let previous_version = previous_version.parse::<jiff::Timestamp>()?;
    let incoming_version = incoming_version.parse::<jiff::Timestamp>()?;
    Ok(incoming_version > previous_version
        || (incoming_version == previous_version && current_read))
}

fn market_update_time(instrument: &BinaryOption) -> Option<&Value> {
    instrument.info.as_ref()?.get("market")?.get("updated_time")
}

fn metadata(instrument: &BinaryOption) -> anyhow::Result<(Market, Event)> {
    let info = instrument
        .info
        .as_ref()
        .context("missing instrument metadata")?;
    let market = serde_json::from_value(
        info.get("market")
            .context("missing market metadata")?
            .clone(),
    )?;
    let mut event_info = info.get("event").context("missing event metadata")?.clone();
    let multiplier = event_info
        .get("fee_multiplier_override")
        .and_then(Value::as_str)
        .map(nautilus_core::serialization::decimal::parse)
        .transpose()?;

    if multiplier.is_some() {
        event_info["fee_multiplier_override"] = Value::Null;
    }

    let mut event: Event = serde_json::from_value(event_info)?;
    if let Some(multiplier) = multiplier {
        event.fee_multiplier_override = Field::Value(DecimalNumber(multiplier));
    }

    Ok((market, event))
}

fn rebuild(
    instrument: &BinaryOption,
    market: &Market,
    event: &Event,
) -> anyhow::Result<BinaryOption> {
    let mut updated = parse_instrument(market, event, instrument.ts_init)?;
    if let Some(series) = instrument.info.as_ref().and_then(|info| info.get("series")) {
        let mut info = updated
            .info
            .as_deref()
            .cloned()
            .expect("parsed instrument has metadata");
        info.insert("series".into(), series.clone());
        updated.info = Some(Params::new(info));
    }

    Ok(updated)
}

fn definition(instrument: &BinaryOption) -> anyhow::Result<Value> {
    let mut value = serde_json::to_value(instrument)?;
    let object = value
        .as_object_mut()
        .context("invalid serialized instrument")?;
    object.remove("ts_event");
    object.remove("ts_init");

    if let Some(market) = value["info"]["market"].as_object_mut() {
        for field in [
            "updated_time",
            "yes_bid_dollars",
            "yes_bid_size_fp",
            "yes_ask_dollars",
            "yes_ask_size_fp",
            "no_bid_dollars",
            "no_ask_dollars",
            "last_price_dollars",
            "volume_fp",
            "volume_24h_fp",
            "open_interest_fp",
            "previous_yes_bid_dollars",
            "previous_yes_ask_dollars",
            "previous_price_dollars",
        ] {
            market.remove(field);
        }
    }

    Ok(value)
}

fn same_close(left: InstrumentClose, right: InstrumentClose) -> bool {
    left.instrument_id == right.instrument_id
        && left.close_price == right.close_price
        && left.close_type == right.close_type
        && left.ts_event == right.ts_event
}

fn status(
    market: &Market,
    id: InstrumentId,
    mut timestamp: UnixNanos,
    now: UnixNanos,
) -> anyhow::Result<InstrumentStatus> {
    let open = try_datetime_to_unix_nanos(market.open_time)?;
    let close = try_datetime_to_unix_nanos(market.close_time)?;
    let mut reason = &market.status;

    let action = match reason {
        MarketStatus::Initialized | MarketStatus::Active | MarketStatus::Inactive
            if now >= close =>
        {
            timestamp = close;
            reason = &MarketStatus::Closed;
            MarketStatusAction::Close
        }
        MarketStatus::Initialized if now >= open => {
            timestamp = open;
            reason = &MarketStatus::Active;
            MarketStatusAction::Trading
        }
        MarketStatus::Initialized => MarketStatusAction::PreOpen,
        MarketStatus::Active => MarketStatusAction::Trading,
        MarketStatus::Inactive => MarketStatusAction::Pause,
        MarketStatus::Closed => MarketStatusAction::Close,
        MarketStatus::Determined | MarketStatus::Disputed | MarketStatus::Amended => {
            MarketStatusAction::PostClose
        }
        MarketStatus::Finalized => MarketStatusAction::NotAvailableForTrading,
        MarketStatus::Other(_) => anyhow::bail!("unknown market lifecycle status"),
    };

    let trading = action == MarketStatusAction::Trading;
    Ok(InstrumentStatus::new(
        id,
        action,
        timestamp,
        now,
        Some(Ustr::from(reason.as_ref())),
        None,
        Some(trading),
        Some(trading),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use nautilus_model::{data::Data, instruments::Instrument};
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::*;
    use crate::http::models::PriceRange;

    fn source(name: &str) -> (Market, Event) {
        let value: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();

        (
            serde_json::from_value(value["definitions"][name]["market"].clone()).unwrap(),
            serde_json::from_value(value["definitions"][name]["event"].clone()).unwrap(),
        )
    }

    fn frames() -> Vec<KalshiDataMessage> {
        let value: Value =
            serde_json::from_str(include_str!("../../test_data/lifecycle.json")).unwrap();
        serde_json::from_value(value["frames"].clone()).unwrap()
    }

    fn nanos(time: jiff::Timestamp) -> UnixNanos {
        try_datetime_to_unix_nanos(time).unwrap()
    }

    #[rstest]
    fn stream_grid_pause_and_subtitle_survive_older_rest_and_reject_unversioned_conflict() {
        let tracker = LifecycleTracker::default();
        let (market, event) = source("live");
        let now = nanos(market.open_time);
        let instrument = parse_instrument(&market, &event, now).unwrap();
        let id = instrument.id;
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        tracker
            .subscribe(id, false, true, &context, &sender, now)
            .unwrap();
        tracker
            .apply(instrument.clone(), tracker.begin_read(), &context, &sender)
            .unwrap();

        while events.try_recv().is_ok() {}
        let frames = frames();

        for index in [2, 5, 6] {
            tracker
                .observe(id, &frames[index], &context, &sender, now)
                .unwrap();
        }

        tracker
            .apply(instrument, tracker.begin_read(), &context, &sender)
            .unwrap();
        let cached = context.lock().unwrap()[&id].clone();
        let (current, _) = metadata(&cached).unwrap();
        assert_eq!(current.status.as_ref(), "inactive");
        let expected_ranges: Vec<PriceRange> =
            serde_json::from_value(frames[5].msg["price_ranges"].clone()).unwrap();
        assert_ne!(market.price_ranges, expected_ranges);
        assert_eq!(current.price_ranges, expected_ranges);
        assert_eq!(
            cached.price_increment.as_decimal(),
            "0.001".parse::<Decimal>().unwrap()
        );
        assert_eq!(
            cached.description.unwrap().as_str(),
            "Updated exact subtitle"
        );
        let mut unversioned = market;
        unversioned.updated_time = Field::Missing;
        let unversioned = parse_instrument(&unversioned, &event, now).unwrap();
        assert_eq!(
            tracker
                .apply(unversioned, tracker.begin_read(), &context, &sender)
                .unwrap_err()
                .to_string(),
            "cannot order contradictory unversioned REST metadata after lifecycle evidence"
        );
        let output: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();

        let statuses: Vec<_> = output
            .iter()
            .filter_map(|event| {
                if let DataEvent::Data(Data::InstrumentStatus(status)) = event {
                    Some(status)
                } else {
                    None
                }
            })
            .collect();

        assert_eq!(statuses.len(), 1);
        let status = statuses[0];
        assert_eq!(status.instrument_id, id);
        assert_eq!(status.action, MarketStatusAction::Pause);
        assert_eq!(status.reason, Some(Ustr::from("inactive")));
        assert_eq!(status.trading_event, None);
        assert_eq!(status.is_trading, Some(false));
        assert_eq!(status.is_quoting, Some(false));
        assert_eq!(status.is_short_sell_restricted, None);
        assert_eq!(
            status.ts_event.as_u64(),
            frames[2].sending_ts_ms.unwrap() * 1_000_000
        );
        assert_eq!(status.ts_init, now);
    }

    #[rstest]
    fn newer_rest_wins_over_queued_stream_and_reset_discards_old_reads() {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        let now = nanos(market.open_time);
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let old_read = tracker.begin_read();
        tracker.clear();
        market.updated_time = Field::Value(
            market
                .open_time
                .checked_add(jiff::SignedDuration::from_secs(20))
                .unwrap(),
        );
        market.yes_sub_title = "new REST revision".into();
        let current = parse_instrument(&market, &event, now).unwrap();
        let id = current.id;
        tracker
            .apply(current, tracker.begin_read(), &context, &sender)
            .unwrap();
        tracker
            .observe(id, &frames()[2], &context, &sender, now)
            .unwrap();
        market.yes_sub_title = "obsolete request".into();
        let obsolete = parse_instrument(&market, &event, now).unwrap();
        tracker
            .apply(obsolete, old_read, &context, &sender)
            .unwrap();
        assert_eq!(
            context.lock().unwrap()[&id].description.unwrap().as_str(),
            "new REST revision"
        );
        assert_eq!(
            metadata(&context.lock().unwrap()[&id])
                .unwrap()
                .0
                .status
                .as_ref(),
            "active"
        );
        assert!(matches!(
            events.try_recv().unwrap(),
            DataEvent::Data(Data::Instrument(_))
        ));
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    fn implicit_open_close_and_expiry_do_not_create_settlement() {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        market.status = "initialized".parse().unwrap();
        let open = nanos(market.open_time);
        let close = nanos(market.close_time);
        let before = UnixNanos::from(open.as_u64() - 1);
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let instrument = parse_instrument(&market, &event, before).unwrap();
        let id = instrument.id;
        tracker
            .subscribe(id, false, true, &context, &sender, before)
            .unwrap();
        tracker
            .subscribe(id, true, true, &context, &sender, before)
            .unwrap();
        tracker
            .apply(instrument, tracker.begin_read(), &context, &sender)
            .unwrap();
        let mut output: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        tracker.tick(&context, &sender, open, |_| false).unwrap();
        assert!(events.try_recv().is_err());
        tracker.tick(&context, &sender, open, |_| true).unwrap();
        tracker.tick(&context, &sender, close, |_| true).unwrap();
        tracker
            .tick(
                &context,
                &sender,
                nanos(market.latest_expiration_time),
                |_| true,
            )
            .unwrap();
        output.extend(std::iter::from_fn(|| events.try_recv().ok()));

        let statuses: Vec<_> = output
            .iter()
            .filter_map(|event| {
                if let DataEvent::Data(Data::InstrumentStatus(status)) = event {
                    Some(status)
                } else {
                    None
                }
            })
            .collect();

        assert_eq!(
            statuses
                .iter()
                .map(|status| status.action)
                .collect::<Vec<_>>(),
            vec![
                MarketStatusAction::PreOpen,
                MarketStatusAction::Trading,
                MarketStatusAction::Close
            ]
        );
        assert_eq!(statuses[1].ts_event, open);
        assert_eq!(statuses[2].ts_event, close);
        assert_eq!(output.len(), 4);
    }

    #[rstest]
    fn pending_final_close_is_emitted_while_metadata_is_recovering() {
        let tracker = LifecycleTracker::default();
        let (market, event) = source("settled");
        let now = nanos(market.close_time);
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let instrument = parse_instrument(&market, &event, now).unwrap();
        let id = instrument.id;
        tracker
            .apply(instrument, tracker.begin_read(), &context, &sender)
            .unwrap();
        assert!(matches!(
            events.try_recv().unwrap(),
            DataEvent::Data(Data::Instrument(_))
        ));

        let mut state = tracker.state.lock().unwrap();
        state.entries.get_mut(&id).unwrap().close_demand = 1;
        drop(state);

        tracker.tick(&context, &sender, now, |_| false).unwrap();

        let DataEvent::Data(Data::InstrumentClose(close)) = events.try_recv().unwrap() else {
            panic!("expected the pending final close");
        };

        assert_eq!(
            close,
            parse_instrument_close(&market, &event, now)
                .unwrap()
                .unwrap()
        );

        tracker.tick(&context, &sender, now, |_| false).unwrap();
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    #[case::payout(false)]
    #[case::timestamp(true)]
    fn final_evidence_emits_once_survives_reconnect_and_rejects_conflicts(
        #[case] change_timestamp: bool,
    ) {
        let tracker = LifecycleTracker::default();
        let (market, event) = source("settled");
        let now = nanos(market.latest_expiration_time);
        let instrument = parse_instrument(&market, &event, now).unwrap();
        let id = instrument.id;
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        tracker
            .subscribe(id, true, true, &context, &sender, now)
            .unwrap();
        tracker
            .apply(instrument.clone(), tracker.begin_read(), &context, &sender)
            .unwrap();
        tracker
            .apply(instrument.clone(), tracker.begin_read(), &context, &sender)
            .unwrap();
        let mut nonfinal = market.clone();
        nonfinal.status = "determined".parse().unwrap();
        tracker
            .apply(
                parse_instrument(&nonfinal, &event, now).unwrap(),
                tracker.begin_read(),
                &context,
                &sender,
            )
            .unwrap();
        let mut conflict = market.clone();
        if change_timestamp {
            conflict.settlement_ts = Field::Value(market.open_time);
        } else {
            conflict.settlement_value_dollars =
                Field::Value(crate::http::models::FixedPoint(Decimal::ZERO));
        }

        let mut conflict = parse_instrument(&conflict, &event, now).unwrap();
        assert_eq!(
            tracker
                .response_guard([&mut conflict], None)
                .unwrap_err()
                .to_string(),
            "REST instrument response contradicts newer lifecycle metadata"
        );
        assert_eq!(
            tracker
                .apply(conflict, tracker.begin_read(), &context, &sender)
                .unwrap_err()
                .to_string(),
            "conflicting final settlement evidence"
        );
        let output: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(output.len(), 2);

        let DataEvent::Data(Data::InstrumentClose(close)) = &output[1] else {
            panic!()
        };

        assert_eq!(
            *close,
            parse_instrument_close(&market, &event, now)
                .unwrap()
                .unwrap()
        );
        assert_eq!(
            metadata(&context.lock().unwrap()[&id])
                .unwrap()
                .0
                .status
                .as_ref(),
            "finalized"
        );
        let restarted = LifecycleTracker::default();
        let restored = Mutex::new(HashMap::new());
        restarted
            .subscribe(id, true, true, &restored, &sender, now)
            .unwrap();
        restarted
            .apply(instrument, restarted.begin_read(), &restored, &sender)
            .unwrap();
        assert!(matches!(
            events.try_recv().unwrap(),
            DataEvent::Data(Data::Instrument(_))
        ));

        let DataEvent::Data(Data::InstrumentClose(recovered)) = events.try_recv().unwrap() else {
            panic!()
        };

        assert_eq!(recovered, *close);
    }

    #[rstest]
    fn lifecycle_transcript_preserves_every_transition_and_changes_definitions_only_when_needed() {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        market.status = "initialized".parse().unwrap();
        market.open_time = market
            .open_time
            .checked_add(jiff::SignedDuration::from_secs(2))
            .unwrap();
        let initial = nanos(market.created_time);
        let instrument = parse_instrument(&market, &event, initial).unwrap();
        let id = instrument.id;
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        tracker
            .subscribe(id, false, true, &context, &sender, initial)
            .unwrap();
        tracker
            .subscribe(id, true, true, &context, &sender, initial)
            .unwrap();
        tracker
            .apply(instrument, tracker.begin_read(), &context, &sender)
            .unwrap();

        while events.try_recv().is_ok() {}
        let transcript = frames();
        for frame in &transcript {
            let now = UnixNanos::from(frame.sending_ts_ms.unwrap() * 1_000_000);
            tracker.observe(id, frame, &context, &sender, now).unwrap();
            tracker.observe(id, frame, &context, &sender, now).unwrap();
        }

        tracker
            .observe(
                id,
                &transcript[3],
                &context,
                &sender,
                UnixNanos::from(transcript[8].sending_ts_ms.unwrap() * 1_000_000),
            )
            .unwrap();

        let output: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();

        let statuses: Vec<_> = output
            .iter()
            .filter_map(|event| {
                if let DataEvent::Data(Data::InstrumentStatus(status)) = event {
                    Some(status)
                } else {
                    None
                }
            })
            .collect();

        assert_eq!(
            statuses
                .iter()
                .map(|status| (status.action, status.reason.unwrap().to_string()))
                .collect::<Vec<_>>(),
            vec![
                (MarketStatusAction::Trading, "active".into()),
                (MarketStatusAction::Pause, "inactive".into()),
                (MarketStatusAction::Trading, "active".into()),
                (MarketStatusAction::Close, "closed".into()),
                (MarketStatusAction::PostClose, "determined".into())
            ]
        );
        assert!(
            output
                .iter()
                .all(|event| !matches!(event, DataEvent::Data(Data::InstrumentClose(_))))
        );
        let current = context.lock().unwrap()[&id].clone();
        assert_eq!(current.price_precision, 6);
        assert_eq!(current.size_precision, 2);
        assert_eq!(
            current.description.unwrap().as_str(),
            "Updated exact subtitle"
        );
        assert_eq!(
            metadata(&current).unwrap().0.close_time.as_second(),
            transcript[4].msg["close_ts"].as_i64().unwrap()
        );
        assert_eq!(
            current.price_increment.as_decimal(),
            "0.001".parse::<Decimal>().unwrap()
        );
    }

    #[rstest]
    fn rest_dispute_amendment_expiry_and_grid_refresh_emit_meaningful_changes() {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let id = crate::common::parse::parse_instrument_id(&market.ticker).unwrap();
        let now = nanos(market.close_time);
        tracker
            .subscribe(id, false, true, &context, &sender, now)
            .unwrap();

        for (index, status) in ["determined", "disputed", "amended"]
            .into_iter()
            .enumerate()
        {
            market.status = status.parse().unwrap();
            market.updated_time = Field::Value(
                market
                    .close_time
                    .checked_add(jiff::SignedDuration::from_secs(index as i64 + 1))
                    .unwrap(),
            );
            market.latest_expiration_time = market
                .latest_expiration_time
                .checked_add(jiff::SignedDuration::from_secs(1))
                .unwrap();
            market.price_ranges =
                serde_json::from_value(frames()[5].msg["price_ranges"].clone()).unwrap();
            let instrument = parse_instrument(&market, &event, now).unwrap();
            tracker
                .apply(instrument.clone(), tracker.begin_read(), &context, &sender)
                .unwrap();
            tracker
                .apply(instrument, tracker.begin_read(), &context, &sender)
                .unwrap();
        }

        let output: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(output.len(), 6);

        for (index, status) in ["determined", "disputed", "amended"]
            .into_iter()
            .enumerate()
        {
            let DataEvent::Data(Data::Instrument(instrument)) = &output[index * 2] else {
                panic!()
            };

            let InstrumentAny::BinaryOption(instrument) = instrument.as_ref() else {
                panic!()
            };

            assert_eq!(instrument.id, id);
            assert_eq!(
                instrument.info.as_ref().unwrap()["market"]["price_ranges"],
                frames()[5].msg["price_ranges"]
            );
            assert_eq!(
                instrument.price_increment.as_decimal(),
                "0.001".parse::<Decimal>().unwrap()
            );

            let DataEvent::Data(Data::InstrumentStatus(value)) = &output[index * 2 + 1] else {
                panic!()
            };

            assert_eq!(value.action, MarketStatusAction::PostClose);
            assert_eq!(value.reason.unwrap().as_str(), status);
            assert_eq!(
                value.ts_event,
                UnixNanos::from(now.as_u64() + (index as u64 + 1) * 1_000_000_000)
            );
            assert_eq!(value.ts_init, now);
        }

        assert_eq!(
            context.lock().unwrap()[&id].expiration_ns,
            nanos(market.latest_expiration_time)
        );
    }

    #[rstest]
    fn status_and_close_demand_have_independent_reference_counts() {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        let now = nanos(market.open_time);
        let id = crate::common::parse::parse_instrument_id(&market.ticker).unwrap();
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        tracker
            .subscribe(id, false, true, &context, &sender, now)
            .unwrap();
        tracker
            .subscribe(id, false, true, &context, &sender, now)
            .unwrap();
        tracker
            .subscribe(id, true, true, &context, &sender, now)
            .unwrap();
        tracker
            .apply(
                parse_instrument(&market, &event, now).unwrap(),
                tracker.begin_read(),
                &context,
                &sender,
            )
            .unwrap();

        while events.try_recv().is_ok() {}
        tracker
            .subscribe(id, false, false, &context, &sender, now)
            .unwrap();
        tracker
            .subscribe(id, true, false, &context, &sender, now)
            .unwrap();
        tracker
            .tick(&context, &sender, nanos(market.close_time), |_| true)
            .unwrap();

        let DataEvent::Data(Data::InstrumentStatus(status)) = events.try_recv().unwrap() else {
            panic!()
        };

        assert_eq!(status.action, MarketStatusAction::Close);
        assert_eq!(status.instrument_id, id);
        tracker
            .subscribe(
                id,
                false,
                false,
                &context,
                &sender,
                nanos(market.close_time),
            )
            .unwrap();
        market.status = "finalized".parse().unwrap();
        market.settlement_ts = Field::Value(market.close_time);
        market.settlement_value_dollars =
            Field::Value(crate::http::models::FixedPoint("0.33".parse().unwrap()));
        tracker
            .apply(
                parse_instrument(&market, &event, now).unwrap(),
                tracker.begin_read(),
                &context,
                &sender,
            )
            .unwrap();
        assert!(matches!(
            events.try_recv().unwrap(),
            DataEvent::Data(Data::Instrument(_))
        ));
        assert!(events.try_recv().is_err());
        tracker
            .subscribe(id, true, true, &context, &sender, now)
            .unwrap();
        tracker
            .subscribe(id, true, true, &context, &sender, now)
            .unwrap();
        tracker
            .subscribe(id, true, false, &context, &sender, now)
            .unwrap();
        tracker.tick(&context, &sender, now, |_| true).unwrap();

        let DataEvent::Data(Data::InstrumentClose(close)) = events.try_recv().unwrap() else {
            panic!()
        };

        assert_eq!(
            close,
            parse_instrument_close(&market, &event, now)
                .unwrap()
                .unwrap()
        );
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    fn notification_without_venue_time_requires_fresh_rest_instead_of_overwriting_state() {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        let now = nanos(market.open_time);
        let id = crate::common::parse::parse_instrument_id(&market.ticker).unwrap();
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        tracker
            .subscribe(id, false, true, &context, &sender, now)
            .unwrap();
        tracker
            .apply(
                parse_instrument(&market, &event, now).unwrap(),
                tracker.begin_read(),
                &context,
                &sender,
            )
            .unwrap();

        while events.try_recv().is_ok() {}
        let mut frame = frames()[2].clone();
        frame.sending_ts_ms = None;
        tracker
            .observe(
                id,
                &frame,
                &context,
                &sender,
                UnixNanos::from(now.as_u64() + 10_000_000_000),
            )
            .unwrap();
        assert_eq!(
            metadata(&context.lock().unwrap()[&id])
                .unwrap()
                .0
                .status
                .as_ref(),
            "active"
        );
        assert!(events.try_recv().is_err());
        market.status = "inactive".parse().unwrap();
        market.updated_time = Field::Value(
            market
                .open_time
                .checked_add(jiff::SignedDuration::from_secs(3))
                .unwrap(),
        );
        tracker
            .apply(
                parse_instrument(&market, &event, now).unwrap(),
                tracker.begin_read(),
                &context,
                &sender,
            )
            .unwrap();
        assert!(matches!(
            events.try_recv().unwrap(),
            DataEvent::Data(Data::Instrument(_))
        ));

        let DataEvent::Data(Data::InstrumentStatus(status)) = events.try_recv().unwrap() else {
            panic!()
        };

        assert_eq!(status.action, MarketStatusAction::Pause);
        assert_eq!(status.reason, Some(Ustr::from("inactive")));
        assert_eq!(status.ts_event.as_u64(), now.as_u64() + 3_000_000_000);
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    fn correlated_responses_cannot_overwrite_newer_stream_metadata() {
        let tracker = LifecycleTracker::default();
        let (market, event) = source("live");
        let now = nanos(market.open_time);
        let mut instrument = parse_instrument(&market, &event, now).unwrap();
        let id = instrument.id;
        let context = Mutex::new(HashMap::new());
        let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        tracker
            .apply(instrument.clone(), tracker.begin_read(), &context, &sender)
            .unwrap();
        tracker
            .observe(id, &frames()[5], &context, &sender, now)
            .unwrap();
        assert_eq!(
            tracker
                .response_guard([&mut instrument], None)
                .unwrap_err()
                .to_string(),
            "REST instrument response contradicts newer lifecycle metadata"
        );
        let mut latest = context.lock().unwrap()[&id].clone();
        assert!(tracker.response_guard([&mut latest], None).is_ok());
        assert_eq!(
            latest.price_increment.as_decimal(),
            "0.001".parse::<Decimal>().unwrap()
        );
    }

    #[rstest]
    #[case::event("event")]
    #[case::series("series")]
    fn older_metadata_revision_cannot_replace_newer_metadata(#[case] record: &str) {
        let tracker = LifecycleTracker::default();
        let (market, event) = source("live");
        let now = nanos(market.open_time);
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let mut current = parse_instrument(&market, &event, now).unwrap();
        let values: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();

        let mut info = current.info.as_deref().unwrap().clone();
        if record == "series" {
            info.insert(record.into(), values["series"]["series"].clone());
        }

        info[record]["last_updated_ts"] = serde_json::to_value(market.open_time).unwrap();
        info[record]["title"] = "new metadata title".into();
        current.info = Some(Params::new(info.clone()));
        let id = current.id;
        tracker
            .apply(current.clone(), tracker.begin_read(), &context, &sender)
            .unwrap();

        while events.try_recv().is_ok() {}
        let mut older = current.clone();
        let mut info_older = info.clone();
        info_older[record]["last_updated_ts"] = serde_json::to_value(market.created_time).unwrap();
        info_older[record]["title"] = "old metadata title".into();
        older.info = Some(Params::new(info_older));
        tracker
            .apply(older, tracker.begin_read(), &context, &sender)
            .unwrap();
        assert_eq!(
            context.lock().unwrap()[&id].info.as_ref().unwrap()[record]["title"],
            "new metadata title"
        );
        assert!(events.try_recv().is_err());
        let pending = tracker.begin_read();
        tracker
            .apply(current.clone(), tracker.begin_read(), &context, &sender)
            .unwrap();
        info["market"]["updated_time"] = serde_json::to_value(market.close_time).unwrap();
        info[record]
            .as_object_mut()
            .unwrap()
            .remove("last_updated_ts");
        current.info = Some(Params::new(info));
        tracker
            .apply(current.clone(), pending, &context, &sender)
            .unwrap();
        assert!(events.try_recv().is_err());
        let missing = tracker.apply(current, tracker.begin_read(), &context, &sender);
        assert_eq!(
            missing.unwrap_err().to_string(),
            format!("{record} revision is unavailable after versioned {record} metadata")
        );
        assert_eq!(
            context.lock().unwrap()[&id].info.as_ref().unwrap()[record]["title"],
            "new metadata title"
        );
    }

    #[rstest]
    #[case::equal_event_revision("event", true)]
    #[case::equal_series_revision("series", true)]
    #[case::unversioned_event("event", false)]
    #[case::unversioned_series("series", false)]
    fn earlier_market_read_cannot_rollback_other_metadata(
        #[case] record: &str,
        #[case] versioned: bool,
    ) {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        let now = nanos(market.open_time);
        let context = Mutex::new(HashMap::new());
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let pending = tracker.begin_read();

        market.updated_time = Field::Value(market.open_time);
        let mut current = parse_instrument(&market, &event, now).unwrap();
        let id = current.id;
        let mut info = current.info.as_deref().unwrap().clone();

        if record == "series" {
            let fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
            info.insert(record.into(), fixtures["series"]["series"].clone());
        }

        let fields = info[record].as_object_mut().unwrap();
        fields.insert("title".into(), "new metadata title".into());
        fields.remove("last_updated_ts");
        if versioned {
            fields.insert(
                "last_updated_ts".into(),
                serde_json::to_value(market.open_time).unwrap(),
            );
        }

        current.info = Some(Params::new(info.clone()));
        tracker
            .apply(current.clone(), tracker.begin_read(), &context, &sender)
            .unwrap();

        info["market"]["updated_time"] = serde_json::to_value(market.close_time).unwrap();
        info[record]["title"] = "obsolete metadata title".into();
        let mut obsolete = current.clone();
        obsolete.info = Some(Params::new(info));
        tracker.apply(obsolete, pending, &context, &sender).unwrap();

        assert_eq!(context.lock().unwrap()[&id].info, current.info);
        assert_eq!(events.len(), 1);
    }

    #[rstest]
    fn repeated_unversioned_final_evidence_cannot_replace_instrument_metadata() {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("settled");
        market.updated_time = Field::Value(market.close_time);
        let now = nanos(market.close_time);
        let instrument = parse_instrument(&market, &event, now).unwrap();
        let id = instrument.id;
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        tracker
            .apply(instrument, tracker.begin_read(), &context, &sender)
            .unwrap();

        while events.try_recv().is_ok() {}
        let expected = context.lock().unwrap()[&id].description;
        market.updated_time = Field::Missing;
        market.yes_sub_title = "older unordered subtitle".into();
        let result = tracker.apply(
            parse_instrument(&market, &event, now).unwrap(),
            tracker.begin_read(),
            &context,
            &sender,
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "cannot order contradictory unversioned REST metadata after lifecycle evidence"
        );
        assert_eq!(context.lock().unwrap()[&id].description, expected);
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    fn newer_venue_time_from_an_earlier_read_keeps_the_serial_watermark() {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        let now = nanos(market.open_time);
        let context = Mutex::new(HashMap::new());
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let older_read = tracker.begin_read();
        let unversioned_read = tracker.begin_read();
        let newer_read = tracker.begin_read();

        market.updated_time = Field::Value(market.open_time);
        market.yes_sub_title = "earlier market revision".into();
        let first = parse_instrument(&market, &event, now).unwrap();
        let id = first.id;
        tracker.apply(first, newer_read, &context, &sender).unwrap();

        market.updated_time = Field::Value(market.close_time);
        market.yes_sub_title = "later market revision".into();
        tracker
            .apply(
                parse_instrument(&market, &event, now).unwrap(),
                older_read,
                &context,
                &sender,
            )
            .unwrap();

        market.updated_time = Field::Missing;
        market.yes_sub_title = "unversioned market revision".into();
        tracker
            .apply(
                parse_instrument(&market, &event, now).unwrap(),
                unversioned_read,
                &context,
                &sender,
            )
            .unwrap();

        let current = context.lock().unwrap().get(&id).unwrap().clone();
        assert_eq!(
            current.description.unwrap().as_str(),
            "later market revision"
        );
        assert_eq!(current.ts_event, nanos(market.close_time));
        assert_eq!(events.len(), 2);
    }

    #[rstest]
    fn equivalent_settlement_response_retains_the_accepted_market_revision() {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        let now = nanos(market.open_time);
        let context = Mutex::new(HashMap::new());
        let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();

        market.updated_time = Field::Value(market.close_time);
        let current = parse_instrument(&market, &event, now).unwrap();
        let id = current.id;
        tracker
            .apply(current, tracker.begin_read(), &context, &sender)
            .unwrap();

        market.updated_time = Field::Value(market.open_time);
        market.status = MarketStatus::Finalized;
        market.result = "no".parse().unwrap();
        market.settlement_value_dollars =
            Field::Value(crate::http::models::FixedPoint(Decimal::ZERO));
        market.settlement_ts = Field::Value(market.close_time);
        let mut response = parse_instrument(&market, &event, now).unwrap();
        tracker
            .apply(response.clone(), tracker.begin_read(), &context, &sender)
            .unwrap();
        let accepted = context.lock().unwrap()[&id].clone();
        assert_eq!(
            definition(&response).unwrap(),
            definition(&accepted).unwrap()
        );
        assert_ne!(market_update_time(&response), market_update_time(&accepted));

        drop(tracker.response_guard([&mut response], None).unwrap());
        assert_eq!(response.info, accepted.info);
    }

    #[rstest]
    #[case::overlap(false)]
    #[case::bootstrap(true)]
    fn stale_first_final_evidence_preserves_metadata_and_is_repeatable(#[case] bootstrap: bool) {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        let now = nanos(market.open_time);
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();

        let mut finalized = market.clone();
        finalized.status = MarketStatus::Finalized;
        finalized.result = "no".parse().unwrap();

        finalized.updated_time = if bootstrap {
            Field::Value(market.open_time)
        } else {
            Field::Missing
        };

        finalized.settlement_value_dollars =
            Field::Value(crate::http::models::FixedPoint(Decimal::ZERO));
        finalized.settlement_ts = Field::Value(market.close_time);
        let stale = parse_instrument(&finalized, &event, now).unwrap();
        let id = stale.id;
        let pending = tracker.begin_read();

        market.updated_time = Field::Value(market.close_time);
        market.result = "yes".parse().unwrap();
        market.yes_sub_title = "new subtitle".into();
        let mut revised_event = event.clone();
        revised_event.last_updated_ts = Field::Value(market.close_time);
        let mut current = parse_instrument(&market, &revised_event, now).unwrap();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut info = current.info.as_deref().unwrap().clone();
        info.insert("series".into(), fixtures["series"]["series"].clone());
        info["series"]["last_updated_ts"] = serde_json::to_value(market.close_time).unwrap();
        info["series"]["fee_multiplier"] = "1.75".into();
        current.info = Some(Params::new(info));
        tracker
            .subscribe(id, true, true, &context, &sender, now)
            .unwrap();
        tracker
            .apply(current.clone(), tracker.begin_read(), &context, &sender)
            .unwrap();
        assert!(matches!(
            events.try_recv().unwrap(),
            DataEvent::Data(Data::Instrument(_))
        ));

        let stamp = if bootstrap {
            context.lock().unwrap().clear();
            tracker.begin_read()
        } else {
            pending
        };

        let prefinal_read = tracker.begin_read();

        tracker
            .apply(stale.clone(), stamp, &context, &sender)
            .unwrap();

        let DataEvent::Data(Data::Instrument(published)) = events.try_recv().unwrap() else {
            panic!("expected final instrument definition");
        };

        let InstrumentAny::BinaryOption(published) = *published else {
            panic!("expected a Kalshi binary option");
        };

        let info = published.info.as_ref().unwrap();
        assert_eq!(published.description, current.description);
        assert_eq!(published.ts_event, current.ts_event);
        assert_eq!(info["event"], current.info.as_ref().unwrap()["event"]);
        assert_eq!(info["series"], current.info.as_ref().unwrap()["series"]);
        assert_eq!(info["market"]["status"], "finalized");
        assert_eq!(info["market"]["result"], "no");

        let DataEvent::Data(Data::InstrumentClose(close)) = events.try_recv().unwrap() else {
            panic!("expected final settlement");
        };

        assert_eq!(
            close,
            parse_instrument_close(&finalized, &event, now)
                .unwrap()
                .unwrap()
        );

        if bootstrap {
            let mut prefinal = market.clone();
            prefinal.updated_time = Field::Missing;
            tracker
                .apply(
                    rebuild(&current, &prefinal, &revised_event).unwrap(),
                    prefinal_read,
                    &context,
                    &sender,
                )
                .unwrap();
            assert!(events.try_recv().is_err());

            let filters = Params::new(
                [("max_updated_ts".into(), market.open_time.as_second().into())]
                    .into_iter()
                    .collect(),
            );

            let mut filtered = stale.clone();
            assert_eq!(
                tracker
                    .response_guard([&mut filtered], Some(&filters))
                    .unwrap_err()
                    .to_string(),
                "definition does not satisfy request filters"
            );
        }

        let pending = tracker.begin_read();
        let mut without_result = finalized.clone();
        without_result.result = "".parse().unwrap();
        let resultless_replay = parse_instrument(&without_result, &event, now).unwrap();
        for replay in [stale.clone(), resultless_replay] {
            let mut response = replay.clone();
            drop(tracker.response_guard([&mut response], None).unwrap());
            assert_eq!(response.info, published.info);
            assert_eq!(response.description, published.description);
            tracker
                .apply(replay, tracker.begin_read(), &context, &sender)
                .unwrap();
        }

        assert!(events.try_recv().is_err());

        context.lock().unwrap().clear();
        tracker
            .apply(stale, tracker.begin_read(), &context, &sender)
            .unwrap();

        let DataEvent::Data(Data::Instrument(restored)) = events.try_recv().unwrap() else {
            panic!("expected restored instrument definition");
        };

        let accepted = serde_json::to_value(&published).unwrap();

        let InstrumentAny::BinaryOption(restored) = *restored else {
            panic!("expected a Kalshi binary option");
        };

        assert_eq!(serde_json::to_value(restored).unwrap(), accepted);
        assert_eq!(
            serde_json::to_value(&context.lock().unwrap()[&id]).unwrap(),
            accepted
        );
        assert!(events.try_recv().is_err());

        finalized.updated_time = Field::Value(market.close_time);
        finalized.result = "yes".parse().unwrap();
        finalized.yes_sub_title = "later settled metadata".into();
        revised_event.last_updated_ts = Field::Value(market.latest_expiration_time);
        let mut later = rebuild(&current, &finalized, &revised_event).unwrap();
        tracker
            .apply(later.clone(), pending, &context, &sender)
            .unwrap();

        let DataEvent::Data(Data::Instrument(latest)) = events.try_recv().unwrap() else {
            panic!("expected updated settled instrument definition");
        };

        let InstrumentAny::BinaryOption(latest) = *latest else {
            panic!("expected a Kalshi binary option");
        };

        assert_eq!(
            latest.description.unwrap().as_str(),
            "later settled metadata"
        );
        assert_eq!(latest.info.as_ref().unwrap()["market"]["result"], "no");
        assert_eq!(
            latest.info.as_ref().unwrap()["event"]["last_updated_ts"],
            serde_json::to_value(market.latest_expiration_time).unwrap(),
        );
        drop(tracker.response_guard([&mut later], None).unwrap());
        assert_eq!(later.info, latest.info);

        finalized.updated_time = Field::Missing;
        finalized.result = "".parse().unwrap();
        let mut unversioned = rebuild(&current, &finalized, &revised_event).unwrap();
        let pending = tracker.begin_read();
        tracker
            .apply(unversioned.clone(), tracker.begin_read(), &context, &sender)
            .unwrap();
        drop(tracker.response_guard([&mut unversioned], None).unwrap());

        finalized.yes_sub_title = "delayed unversioned subtitle".into();
        tracker
            .apply(
                rebuild(&current, &finalized, &revised_event).unwrap(),
                pending,
                &context,
                &sender,
            )
            .unwrap();

        assert_eq!(unversioned.info, latest.info);
        assert_eq!(context.lock().unwrap()[&id].info, latest.info);
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    #[case::reconnect(true, true, "fresh instrument metadata is unavailable during recovery")]
    #[case::second_pass(false, false, "finalized market has no settlement value")]
    #[case::unsettled(false, true, "finalized market has no settlement value")]
    fn rejected_batch_publishes_nothing_and_leaves_the_tracker_unchanged(
        #[case] stale: bool,
        #[case] reconnect: bool,
        #[case] reason: &str,
    ) {
        let tracker = LifecycleTracker::default();
        let (mut first, event) = source("live");
        first.updated_time = Field::Value(first.close_time);
        let mut second = first.clone();
        second.ticker = "MARKET-B".into();
        let ids = [&first, &second]
            .map(|market| crate::common::parse::parse_instrument_id(&market.ticker).unwrap());
        let now = nanos(first.open_time);
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();

        let batch = |markets: [&Market; 2]| {
            markets
                .map(|market| parse_instrument(market, &event, now).unwrap())
                .to_vec()
        };

        tracker
            .apply_batch(
                batch([&first, &second]),
                Vec::new(),
                tracker.begin_read(),
                &context,
                &sender,
            )
            .unwrap();

        while events.try_recv().is_ok() {}

        if reconnect {
            context.lock().unwrap().clear();
        }

        let previous = format!("{:?}", context.lock().unwrap());

        first.yes_sub_title = "fresh first market".into();
        let mut rejected = second.clone();
        if stale {
            rejected.updated_time = Field::Value(second.open_time);
        } else {
            rejected.status = MarketStatus::Finalized;
        }

        let stamp = tracker.begin_read();
        let before = format!("{:?}", tracker.state.lock().unwrap());
        let error = tracker
            .apply_batch(
                batch([&first, &rejected]),
                Vec::new(),
                stamp,
                &context,
                &sender,
            )
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("failed to load Kalshi markets: {} ({reason})", ids[1])
        );
        assert!(events.try_recv().is_err());
        assert_eq!(format!("{:?}", context.lock().unwrap()), previous);
        assert_eq!(format!("{:?}", tracker.state.lock().unwrap()), before);

        tracker
            .apply_batch(
                batch([&first, &second]),
                Vec::new(),
                tracker.begin_read(),
                &context,
                &sender,
            )
            .unwrap();

        let published: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| match event {
                DataEvent::Data(Data::Instrument(instrument)) => instrument.id(),
                _ => panic!("expected a definition"),
            })
            .collect();

        let expected = if reconnect { &ids[..] } else { &ids[..1] };
        assert_eq!(published, expected);
        assert_eq!(
            context.lock().unwrap()[&ids[0]]
                .description
                .unwrap()
                .as_str(),
            "fresh first market"
        );
    }

    #[rstest]
    fn failed_commit_names_the_market() {
        let tracker = LifecycleTracker::default();
        let (market, event) = source("live");
        let instrument = parse_instrument(&market, &event, nanos(market.open_time)).unwrap();
        let id = instrument.id;
        let context = Mutex::new(HashMap::new());
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();

        drop(events);
        let error = tracker
            .apply_batch(
                vec![instrument],
                Vec::new(),
                tracker.begin_read(),
                &context,
                &sender,
            )
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("failed to publish Kalshi market {id}: instrument event receiver closed")
        );
    }

    #[rstest]
    fn deactivation_flag_resumes_open_market_and_survives_stale_rest() {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        let now = nanos(market.open_time);
        let instrument = parse_instrument(&market, &event, now).unwrap();
        let id = instrument.id;
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        tracker
            .subscribe(id, false, true, &context, &sender, now)
            .unwrap();
        tracker
            .apply(instrument, tracker.begin_read(), &context, &sender)
            .unwrap();

        while events.try_recv().is_ok() {}
        let frames = frames();
        for frame in [&frames[2], &frames[3]] {
            tracker.observe(id, frame, &context, &sender, now).unwrap();
        }

        market.status = "inactive".parse().unwrap();
        tracker
            .apply(
                parse_instrument(&market, &event, now).unwrap(),
                tracker.begin_read(),
                &context,
                &sender,
            )
            .unwrap();

        let statuses: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| {
                if let DataEvent::Data(Data::InstrumentStatus(status)) = event {
                    Some(status)
                } else {
                    None
                }
            })
            .collect();

        assert_eq!(
            statuses,
            vec![
                InstrumentStatus::new(
                    id,
                    MarketStatusAction::Pause,
                    UnixNanos::from(frames[2].sending_ts_ms.unwrap() * 1_000_000),
                    now,
                    Some(Ustr::from("inactive")),
                    None,
                    Some(false),
                    Some(false),
                    None
                ),
                InstrumentStatus::new(
                    id,
                    MarketStatusAction::Trading,
                    UnixNanos::from(frames[3].sending_ts_ms.unwrap() * 1_000_000),
                    now,
                    Some(Ustr::from("active")),
                    None,
                    Some(true),
                    Some(true),
                    None
                ),
            ]
        );
        assert_eq!(
            metadata(&context.lock().unwrap()[&id])
                .unwrap()
                .0
                .status
                .as_ref(),
            "active"
        );
    }

    #[rstest]
    #[case::initialized("initialized")]
    #[case::closed("closed")]
    #[case::determined("determined")]
    #[case::disputed("disputed")]
    #[case::amended("amended")]
    fn pause_flags_do_not_change_non_open_markets(#[case] initial: &str) {
        let tracker = LifecycleTracker::default();
        let (mut market, event) = source("live");
        market.status = initial.parse().unwrap();
        let now = UnixNanos::from(nanos(market.open_time).as_u64() - 1_000_000_000);
        let instrument = parse_instrument(&market, &event, now).unwrap();
        let id = instrument.id;
        let context = Mutex::new(HashMap::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        tracker
            .subscribe(id, false, true, &context, &sender, now)
            .unwrap();
        tracker
            .apply(instrument, tracker.begin_read(), &context, &sender)
            .unwrap();

        while events.try_recv().is_ok() {}
        let frames = frames();
        for frame in [&frames[2], &frames[3]] {
            tracker.observe(id, frame, &context, &sender, now).unwrap();
        }

        assert!(events.try_recv().is_err());
        assert_eq!(
            metadata(&context.lock().unwrap()[&id])
                .unwrap()
                .0
                .status
                .as_ref(),
            initial
        );

        if initial == "initialized" {
            let open = nanos(market.open_time);
            tracker.tick(&context, &sender, open, |_| true).unwrap();

            let DataEvent::Data(Data::InstrumentStatus(status)) = events.try_recv().unwrap() else {
                panic!("expected clock-driven open")
            };

            assert_eq!(
                status,
                InstrumentStatus::new(
                    id,
                    MarketStatusAction::Trading,
                    open,
                    open,
                    Some(Ustr::from("active")),
                    None,
                    Some(true),
                    Some(true),
                    None
                )
            );
            assert!(events.try_recv().is_err());
        }
    }

    #[rstest]
    #[case("0.5")]
    #[case("0.1234567890123456789012345678")]
    fn event_fee_override_survives_instrument_metadata_and_rebuild(#[case] value: &str) {
        use crate::http::models::DecimalNumber;
        let (market, mut event) = source("live");
        event.fee_multiplier_override = Field::Value(DecimalNumber(value.parse().unwrap()));
        event.fee_type_override = Field::Value("quadratic".parse().unwrap());
        event.markets = Field::Missing;
        let instrument = parse_instrument(&market, &event, UnixNanos::from(123)).unwrap();
        let (restored_market, restored_event) = metadata(&instrument).unwrap();
        assert_eq!(restored_market, market);
        assert_eq!(restored_event, event);
        let rebuilt = rebuild(&instrument, &restored_market, &restored_event).unwrap();
        assert_eq!(rebuilt.info, instrument.info);
    }
}
