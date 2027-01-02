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

use ahash::AHashMap;
use nautilus_common::{
    live::sender::EventSender,
    messages::{
        DataEvent,
        data::{DataRequestFailed, DataResponse, RequestTrades, TradesResponse},
    },
};
use nautilus_core::{AtomicMap, UnixNanos, datetime::datetime_to_unix_nanos};
use nautilus_live::task::TaskSpawner;
use nautilus_model::{
    data::TradeTick,
    identifiers::{ClientId, InstrumentId},
    instruments::{Instrument, InstrumentAny},
};

use crate::{
    book::sync::spawn_recovery,
    common::lookup_instrument_in_snapshot,
    http::KrakenHttpError,
    websocket::spot_v2::{
        client::KrakenSpotWebSocketClient,
        level_2::{L2BookState, L2Depths, L2ResyncRequest, L2Subscription},
    },
};

mod futures;
mod spot;

pub use futures::KrakenFuturesDataClient;
pub use spot::KrakenSpotDataClient;

fn send_trades_response(
    sender: &EventSender<DataEvent>,
    request: RequestTrades,
    client_id: ClientId,
    trades: Vec<TradeTick>,
    result: Option<Result<(), KrakenHttpError>>,
    ts_init: UnixNanos,
) {
    let request_id = request.request_id;
    let has_trades = !trades.is_empty();

    let response = || {
        DataResponse::Trades(TradesResponse::new(
            request_id,
            client_id,
            request.instrument_ids,
            trades,
            datetime_to_unix_nanos(request.start),
            datetime_to_unix_nanos(request.end),
            ts_init,
            request.params,
        ))
    };

    let failure = match result {
        Some(Ok(())) => None,
        Some(Err(e)) => Some(e.to_string()),
        None => Some("Kraken trades request cancelled".to_string()),
    };

    let event = match failure {
        None => DataEvent::Response(response()),
        Some(reason) => DataEvent::RequestFailed(DataRequestFailed {
            request_id,
            reason,
            response: has_trades.then(response),
        }),
    };

    if let Err(e) = sender.send(event) {
        log::error!("Failed to complete trades request {request_id}: {e}");
    }
}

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
    sender: &EventSender<DataEvent>,
    instruments: &[InstrumentAny],
    publish_unchanged: bool,
) {
    let current = cache.load();
    let mut accepted = Vec::new();
    let mut published = Vec::new();

    for instrument in instruments {
        let previous = current.get(&instrument.id());
        if previous.is_some_and(|previous| previous.ts_init() > instrument.ts_init()) {
            continue;
        }

        if publish_unchanged
            || previous.is_none_or(|previous| instrument_definition_changed(previous, instrument))
        {
            published.push(instrument);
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
