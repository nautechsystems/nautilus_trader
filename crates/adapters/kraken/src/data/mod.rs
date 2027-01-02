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

//! Live market data client implementations for the Kraken adapter.
//!
//! This module provides separate data clients for Kraken Spot and Futures markets:
//!
//! - [`KrakenSpotDataClient`] - For Spot markets using WebSocket v2
//! - [`KrakenFuturesDataClient`] - For Futures markets using the Unified WebSocket, or WebSocket v1
//!   in the demo environment
//!
//! # Supported Data Types
//!
//! ## Spot
//! - Order book deltas and snapshots
//! - Trade ticks
//! - Quote ticks (best bid/ask)
//! - OHLC bars
//!
//! ## Futures
//! - Order book deltas and snapshots
//! - Trade ticks
//! - Quote ticks (best bid/ask)
//! - Mark prices
//! - Index prices (polled over HTTP outside the demo environment)

use std::time::Duration;

use ahash::{AHashMap, AHashSet};
use nautilus_common::{live::sender::EventSender, messages::DataEvent};
use nautilus_core::AtomicMap;
use nautilus_live::task::TaskSpawner;
use nautilus_model::{
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
};

use crate::{
    book::sync::spawn_recovery,
    common::lookup_instrument_in_snapshot,
    websocket::spot_v2::{
        client::KrakenSpotWebSocketClient,
        level_2::{L2BookState, L2Depths, L2ResyncRequest, L2Subscription},
    },
};

mod futures;
mod spot;

pub use futures::KrakenFuturesDataClient;
pub use spot::KrakenSpotDataClient;

fn spawn_l2_resyncs(
    spawner: &TaskSpawner,
    ws_client: &KrakenSpotWebSocketClient,
    books: &mut L2BookState,
    snapshot_timeout: Duration,
    write_timeout: Duration,
    requests: Vec<L2ResyncRequest>,
) {
    for request in requests {
        let id = request.instrument_id;

        let Some(recovery) = books
            .sync
            .get_mut(id)
            .filter(|book| book.position().is_none())
            .and_then(|book| book.claim())
        else {
            continue;
        };

        ws_client.register_l2_recovery(id, request.generation, &recovery);
        let ws_client = ws_client.clone();
        spawn_recovery(
            spawner,
            recovery,
            id,
            snapshot_timeout,
            write_timeout,
            move |cancel, _| {
                let ws_client = ws_client.clone();
                async move {
                    ws_client
                        .recover_l2_book(id, request.generation, cancel)
                        .await
                }
            },
        );
    }
}

fn held_l2_subscriptions(
    depths: &L2Depths,
    instruments: &AtomicMap<InstrumentId, InstrumentAny>,
) -> AHashMap<InstrumentId, L2Subscription> {
    let instruments = instruments.load();
    depths
        .held()
        .into_iter()
        .filter_map(|(symbol, subscription)| {
            lookup_instrument_in_snapshot(&instruments, &symbol)
                .map(|instrument| (instrument.id(), subscription))
        })
        .collect()
}

fn instrument_refresh_interval() -> tokio::time::Interval {
    let period = Duration::from_secs(60);
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

fn apply_instrument_definitions(
    cache_http: impl FnOnce(&[InstrumentAny]),
    cache: &AtomicMap<InstrumentId, InstrumentAny>,
    unpublished: &mut AHashSet<InstrumentId>,
    sender: &EventSender<DataEvent>,
    instruments: &[InstrumentAny],
    publish_unchanged: bool,
) {
    let current = cache.load();
    let mut accepted = Vec::new();
    let mut published = Vec::new();

    for instrument in instruments {
        let id = instrument.id();
        let previous = current.get(&id);
        if previous.is_some_and(|previous| previous.ts_init() > instrument.ts_init()) {
            continue;
        }

        if publish_unchanged
            || previous.is_none_or(|previous| instrument_definition_changed(previous, instrument))
        {
            published.push(instrument);
            unpublished.remove(&id);
        } else {
            unpublished.insert(id);
        }

        accepted.push(instrument.clone());
    }

    if accepted.is_empty() {
        return;
    }

    // An unchanged snapshot still advances freshness against overlapping requests
    cache.rcu(|map| {
        for instrument in &accepted {
            map.insert(instrument.id(), instrument.clone());
        }
    });

    cache_http(&accepted);

    for instrument in published {
        if let Err(e) = sender.send(DataEvent::Data(instrument.clone().into())) {
            log::error!("Failed to send instrument: {e}");
        }
    }
}

/// Publishes any newer locally cached definitions whose latest timestamp has not yet been
/// published before a live instrument response is sent.
///
/// An unchanged periodic refresh advances the data client's local timestamp without publishing,
/// which would otherwise leave the shared cache at an older timestamp and let a delayed live
/// response overwrite it with a definition the data client already rejected.
fn publish_newer_cached_instruments(
    cache: &AtomicMap<InstrumentId, InstrumentAny>,
    unpublished: &mut AHashSet<InstrumentId>,
    sender: &EventSender<DataEvent>,
    response_instruments: &[InstrumentAny],
) {
    if unpublished.is_empty() {
        return;
    }

    let current = cache.load();

    for instrument in response_instruments {
        let id = instrument.id();
        if !unpublished.contains(&id) {
            continue;
        }

        if let Some(newer) = current
            .get(&id)
            .filter(|cached| cached.ts_init() > instrument.ts_init())
        {
            if let Err(e) = sender.send(DataEvent::Data(newer.clone().into())) {
                log::error!("Failed to send newer cached instrument: {e}");
            } else {
                unpublished.remove(&id);
            }
        }
    }
}

fn instrument_definition_changed(previous: &InstrumentAny, current: &InstrumentAny) -> bool {
    previous.price_precision() != current.price_precision()
        || previous.size_precision() != current.size_precision()
        || previous.price_increment() != current.price_increment()
        || previous.size_increment() != current.size_increment()
        || previous.multiplier() != current.multiplier()
        || previous.margin_init() != current.margin_init()
        || previous.margin_maint() != current.margin_maint()
        || previous.base_currency() != current.base_currency()
        || previous.quote_currency() != current.quote_currency()
        || previous.settlement_currency() != current.settlement_currency()
        || previous.is_inverse() != current.is_inverse()
        || previous.min_quantity() != current.min_quantity()
        || previous.raw_symbol() != current.raw_symbol()
        || previous.info() != current.info()
}

#[cfg(test)]
pub(crate) mod tests {
    #[allow(unused_imports)]
    pub(crate) use super::futures::tests::benchmarks::{bench_quotes, bench_snapshots};
}
