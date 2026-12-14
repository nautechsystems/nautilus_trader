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

use std::mem;

use nautilus_common::{live::sender::EventSender, messages::DataEvent};
use nautilus_core::{UnixNanos, datetime::NANOSECONDS_IN_MINUTE};
use nautilus_model::data::{CustomData, Data};
use serde_json::value::RawValue;

use super::{
    super::{
        messages::{Frame, RowIdentity, parse_row},
        replay::ChannelReplay,
    },
    ChannelGrant, Connection, Control, Demand, End,
};
use crate::common::{data_types::AperiodicRowSource, series::AperiodicSeries};

pub(super) fn handle_rows(
    frame: &Frame<'_>,
    control: &Control,
    sender: &EventSender<DataEvent>,
    state: &mut Connection,
    receipt: UnixNanos,
) -> Result<bool, End> {
    let (Some(channel), Some(data)) = (frame.channel, frame.data) else {
        return Ok(false);
    };

    if !frame.replay {
        let source = if frame.snapshot {
            AperiodicRowSource::Snapshot
        } else {
            AperiodicRowSource::Live
        };

        return handle_row(channel, data, source, None, control, sender, state, receipt);
    }

    let Some(open_ms) = frame.time else {
        return Ok(false);
    };

    let remote = state
        .replaying
        .get(channel)
        .filter(|replay| !replay.retired)
        .and_then(|replay| replay.remote.as_ref())
        .or_else(|| {
            state
                .wide_replaying
                .get(channel)
                .filter(|replay| !replay.retired)
                .map(|replay| &replay.remote)
        });

    let Some(id) = remote.and_then(|remote| remote.id.as_deref()) else {
        return Ok(false);
    };

    if frame.snapshot
        || frame.id.is_some_and(|frame_id| frame_id != id)
        || state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.id == id)
    {
        return Ok(false);
    }

    let Ok(rows) = serde_json::from_str::<Vec<&RawValue>>(data.get()) else {
        return Ok(false);
    };

    let mut valid = false;
    for row in rows {
        valid |= handle_row(
            channel,
            row,
            AperiodicRowSource::Replay,
            Some(open_ms),
            control,
            sender,
            state,
            receipt,
        )?;
    }

    Ok(valid)
}

#[expect(clippy::too_many_arguments)]
fn handle_row(
    channel: &str,
    data: &RawValue,
    source: AperiodicRowSource,
    replay_open_ms: Option<u64>,
    control: &Control,
    sender: &EventSender<DataEvent>,
    state: &mut Connection,
    receipt: UnixNanos,
) -> Result<bool, End> {
    let Ok(identity) = serde_json::from_str::<RowIdentity<'_>>(data.get()) else {
        return Ok(false);
    };

    let Ok(Some(series)) = identity.series(channel) else {
        return Ok(false);
    };

    if let Some(revision) = state.wide_revision(series.live_channel()) {
        return handle_wide_row(
            WideRow {
                channel,
                series,
                identity,
                data,
                source,
                replay_open_ms,
                receipt,
                revision,
            },
            control,
            sender,
            state,
        );
    }

    let Some(revision) = state.active.get(&series).map(|entry| entry.revision) else {
        return Ok(false);
    };

    if state.rejected.get(&series) == Some(&revision) {
        return Ok(false);
    }

    let replay = state
        .replaying
        .get_mut(channel)
        .filter(|replay| !replay.retired && replay.series == series && replay.revision == revision);

    if source == AperiodicRowSource::Snapshot
        && !control
            .demand
            .lock()
            .subscriptions
            .get(&series)
            .is_some_and(|entry| entry.revision == revision && entry.options.snapshot)
    {
        return Ok(false);
    }

    let Some((open, data)) = decode_row(
        &series,
        &identity,
        data,
        receipt,
        source,
        &mut state.malformed_warned_minute,
        channel,
    ) else {
        return Ok(false);
    };

    if replay_open_ms.is_some_and(|open_ms| {
        replay
            .as_ref()
            .and_then(|replay| replay.remote.as_ref())
            .is_none_or(|remote| !remote.matches_row_open(open, open_ms))
    }) {
        return Ok(false);
    }

    if let Some(replay) = replay {
        if !replay.buffer(open, data, source) {
            return Err(End::retry("replay buffer limit exceeded"));
        }

        return Ok(true);
    }

    let published = publish(control, sender, &series, revision, open, data)?;
    state.progressed |= published;
    Ok(published)
}

struct WideRow<'a> {
    channel: &'a str,
    series: AperiodicSeries,
    identity: RowIdentity<'a>,
    data: &'a RawValue,
    source: AperiodicRowSource,
    replay_open_ms: Option<u64>,
    receipt: UnixNanos,
    revision: u64,
}

fn handle_wide_row(
    row: WideRow<'_>,
    control: &Control,
    sender: &EventSender<DataEvent>,
    state: &mut Connection,
) -> Result<bool, End> {
    let WideRow {
        channel,
        series,
        identity,
        data,
        source,
        replay_open_ms,
        receipt,
        revision,
    } = row;

    let Some((snapshot, last_open)) = wide_row_interest(&control.demand.lock(), &series, revision)
    else {
        return Ok(false);
    };

    if source == AperiodicRowSource::Snapshot && !snapshot {
        return Ok(false);
    }

    let Some((open, mut data)) = decode_row(
        &series,
        &identity,
        data,
        receipt,
        source,
        &mut state.malformed_warned_minute,
        channel,
    ) else {
        return Ok(false);
    };

    if last_open.is_some_and(|last| open <= last) {
        return Ok(false);
    }

    if let Some(replay) = state.wide_replaying.get_mut(channel)
        && !replay.retired
    {
        if replay_open_ms.is_some_and(|open_ms| !replay.remote.matches_row_open(open, open_ms)) {
            return Ok(false);
        }

        let Some(overflow) = replay.buffer(&series, open, data, source) else {
            return Ok(true);
        };

        replay.remote.warn_unresolved(
            channel,
            series.interval,
            receipt,
            "all-symbol replay buffer limit reached",
        );
        state.progressed |= publish_wide_replay(control, sender, replay, None)?;
        if replay.remote.id.is_some() {
            replay.retire();
        } else {
            state.wide_replaying.remove(channel);
        }

        data = overflow;
    }

    if source == AperiodicRowSource::Replay {
        return Ok(false);
    }

    let published = publish_wide(control, sender, &series, revision, open, data)?;
    state.progressed |= published;
    Ok(published)
}

pub(super) fn publish_wide_replay(
    control: &Control,
    sender: &EventSender<DataEvent>,
    replay: &mut ChannelReplay,
    until: Option<UnixNanos>,
) -> Result<bool, End> {
    let boundary =
        until.and_then(|until| replay.rows.keys().find(|(open, _)| *open >= until).cloned());
    let mut rows = mem::take(&mut replay.rows);
    if let Some(boundary) = boundary {
        replay.rows = rows.split_off(&boundary);
    }

    let mut published = false;
    for ((open, series), row) in rows {
        published |= publish_wide(control, sender, &series, replay.revision, open, row.data)?;
    }

    Ok(published)
}

fn wide_row_interest(
    demand: &Demand,
    series: &AperiodicSeries,
    revision: u64,
) -> Option<(bool, Option<UnixNanos>)> {
    if !demand.running {
        return None;
    }

    let wide = demand
        .channels
        .get(&series.live_channel())
        .filter(|entry| entry.revision == revision && entry.grant == ChannelGrant::Active);

    if let Some(wide) = wide {
        return Some((wide.options.snapshot, wide.last_opens.get(series).copied()));
    }

    let exact = demand
        .subscriptions
        .get(series)
        .filter(|entry| entry.references > 0)?;
    Some((
        exact.options.snapshot,
        exact.last_open.map(|(open, _)| open),
    ))
}

fn publish_wide(
    control: &Control,
    sender: &EventSender<DataEvent>,
    series: &AperiodicSeries,
    revision: u64,
    open: UnixNanos,
    data: CustomData,
) -> Result<bool, End> {
    let mut demand = control.demand.lock();
    if !demand.running {
        return Ok(false);
    }

    let Some(entry) = demand
        .channels
        .get_mut(&series.live_channel())
        .filter(|entry| entry.revision == revision && entry.grant == ChannelGrant::Active)
    else {
        let revision = demand.revision(series);
        drop(demand);

        return match revision {
            Some(revision) => publish(control, sender, series, revision, open, data),
            None => Ok(false),
        };
    };

    if entry
        .last_opens
        .get(series)
        .is_some_and(|last| open <= *last)
    {
        return Ok(false);
    }

    sender
        .send(DataEvent::Data(Data::Custom(data)))
        .map_err(|_| End::terminal("data event receiver closed"))?;
    entry.last_opens.insert(series.clone(), open);
    if let Some(exact) = demand
        .subscriptions
        .get_mut(series)
        .filter(|exact| exact.references > 0)
    {
        exact.last_open = Some((open, exact.revision));
    }

    Ok(true)
}

fn decode_row(
    series: &AperiodicSeries,
    identity: &RowIdentity<'_>,
    data: &RawValue,
    receipt: UnixNanos,
    source: AperiodicRowSource,
    warned_minute: &mut Option<u64>,
    channel: &str,
) -> Option<(UnixNanos, CustomData)> {
    match parse_row(series, identity, data, receipt, source) {
        Ok(row) => Some(row),
        Err(_) => {
            let minute = receipt.as_u64() / NANOSECONDS_IN_MINUTE;
            if *warned_minute != Some(minute) {
                *warned_minute = Some(minute);
                log::warn!("Ignoring malformed Aperiodic row for {channel}");
            }

            None
        }
    }
}

pub(super) fn publish(
    control: &Control,
    sender: &EventSender<DataEvent>,
    series: &AperiodicSeries,
    revision: u64,
    open: UnixNanos,
    data: CustomData,
) -> Result<bool, End> {
    let mut demand = control.demand.lock();
    if !demand.running || demand.revision(series) != Some(revision) {
        return Ok(false);
    }

    let Some(entry) = demand.subscriptions.get_mut(series) else {
        return Ok(false);
    };

    if entry.last_open.is_some_and(|(last, _)| open <= last) {
        return Ok(false);
    }

    sender
        .send(DataEvent::Data(Data::Custom(data)))
        .map_err(|_| End::terminal("data event receiver closed"))?;
    entry.last_open = Some((open, revision));

    if let Some(wide) = demand.channels.get_mut(&series.live_channel()) {
        wide.last_opens
            .entry(series.clone())
            .and_modify(|last| *last = (*last).max(open))
            .or_insert(open);
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    use nautilus_core::time::get_atomic_clock_realtime;
    use rstest::rstest;

    use super::{super::StreamOptions, *};

    #[rstest]
    fn test_pending_wide_grant_tracks_rows_from_released_exact_demand() {
        let frames: Vec<&RawValue> =
            serde_json::from_str(include_str!("../../../test_data/stream.json")).unwrap();
        let frame: Frame<'_> = serde_json::from_str(frames[4].get()).unwrap();
        let raw = frame
            .data
            .unwrap()
            .get()
            .replace("perpetual-BTC-USDT:USDT", "perpetual-ETH-USDT:USDT");
        let raw: &RawValue = serde_json::from_str(&raw).unwrap();
        let identity: RowIdentity<'_> = serde_json::from_str(raw.get()).unwrap();
        let series = identity.series(frame.channel.unwrap()).unwrap().unwrap();
        let receipt = get_atomic_clock_realtime().get_time_ns();
        let (open, data) =
            parse_row(&series, &identity, raw, receipt, AperiodicRowSource::Live).unwrap();
        let channel = series.live_channel();
        let control = Control::default();

        let exact_revision = {
            let mut demand = control.demand.lock();
            demand.running = true;
            demand
                .set_channel(channel, Some(StreamOptions::default()))
                .unwrap();
            demand
                .set(series.clone(), Some(StreamOptions::default()))
                .unwrap();
            demand.revision(&series).unwrap()
        };

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        assert!(
            publish(
                &control,
                &sender,
                &series,
                exact_revision,
                open,
                data.clone()
            )
            .unwrap()
        );

        let wide_revision = {
            let mut demand = control.demand.lock();
            demand.set(series.clone(), None).unwrap();
            let revision = demand.channels[&channel].revision;
            Connection::default().cover_exact_demand(channel, revision, &mut demand);
            revision
        };

        assert!(!publish_wide(&control, &sender, &series, wide_revision, open, data).unwrap());
        assert_eq!(receiver.len(), 1);
    }
}
