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
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::IntoResponse,
    routing::get,
};
use nautilus_common::{
    clients::DataClient,
    live::{get_runtime, runner::replace_data_event_sender},
    messages::{
        DataEvent,
        data::{
            SubscribeBookDeltas, SubscribeBookDepth, UnsubscribeBookDeltas, UnsubscribeBookDepth,
        },
    },
    testing::wait_until_async,
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_live::SocketReconnectRegistry;
use nautilus_model::{
    data::Data,
    enums::{BookType, RecordFlag},
    identifiers::InstrumentId,
    orderbook::OrderBook,
    types::Price,
};
use nautilus_network::mode::ReconnectRequestOutcome;
use nautilus_okx::{
    common::{consts::OKX_CLIENT_ID, enums::OKXInstrumentType},
    config::OKXDataClientConfig,
    data::OKXDataClient,
};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use ustr::Ustr;

const PUBLIC_ENDPOINT: &str = "okx-public-data-streams";
const BUSINESS_ENDPOINT: &str = "okx-business-data-streams";

#[derive(Default)]
struct BookWire {
    connections: AtomicUsize,
    subscriptions: AtomicUsize,
    unsubscriptions: AtomicUsize,
    late_snapshot: AtomicBool,
    drop_snapshots: AtomicUsize,
    dropped: AtomicUsize,
    corrupt_updates: AtomicUsize,
    gaps: AtomicUsize,
    reject: AtomicBool,
    push: tokio::sync::Notify,
    depth_active: AtomicBool,
    deltas_active: AtomicBool,
}

async fn upgrade(ws: WebSocketUpgrade, State(state): State<Arc<BookWire>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| mock(socket, state))
}

fn filter_frame(text: &str, state: &BookWire) -> Option<String> {
    let Ok(mut frame) = serde_json::from_str::<Value>(text) else {
        return Some(text.to_string());
    };

    if !matches!(
        frame["arg"]["channel"].as_str(),
        Some("books" | "books5" | "sprd-books5")
    ) {
        return Some(text.to_string());
    }

    if (frame["action"] == "snapshot" || frame["arg"]["channel"] == "sprd-books5")
        && state
            .drop_snapshots
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    {
        state.dropped.fetch_add(1, Ordering::SeqCst);
        return None;
    }

    if frame["action"] == "update"
        && state
            .corrupt_updates
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    {
        frame["data"][0]["prevSeqId"] = json!(i64::MAX);
        state.gaps.fetch_add(1, Ordering::SeqCst);
    }

    Some(frame.to_string())
}

fn book_frame(snapshot: bool, generation: usize, channel: &str) -> Value {
    let raw = if snapshot {
        include_str!("../../test_data/ws_books_snapshot.json")
    } else {
        include_str!("../../test_data/ws_books_update.json")
    };

    let mut frame: Value = serde_json::from_str(raw).unwrap();
    frame["arg"]["instId"] = json!("BTC-USD");
    let shift = i64::try_from(generation).unwrap() * 100;

    for (side, base, direction) in [("asks", 8_500_i64, 1), ("bids", 8_400, -1)] {
        for (index, level) in frame["data"][0][side]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .enumerate()
        {
            level[0] = json!((base + shift + direction * index as i64).to_string());
        }
    }

    if channel == "books5" {
        frame["arg"]["channel"] = json!(channel);
        frame.as_object_mut().unwrap().remove("action");
        for side in ["bids", "asks"] {
            frame["data"][0][side].as_array_mut().unwrap().truncate(5);
        }
    }

    if channel == "sprd-books5" {
        frame["arg"] = json!({"channel": channel, "sprdId": "BTC-USDT_BTC-USDT-SWAP"});
        frame.as_object_mut().unwrap().remove("action");
        for side in ["asks", "bids"] {
            let levels = frame["data"][0][side].as_array_mut().unwrap();
            levels.truncate(5);

            for level in levels {
                let level = level.as_array_mut().unwrap();
                level.truncate(3);
                level[1] = json!("1.000");
            }
        }
    }

    frame
}

async fn mock(mut socket: WebSocket, state: Arc<BookWire>) {
    state.connections.fetch_add(1, Ordering::SeqCst);
    let mut deltas_channel = "books";

    loop {
        tokio::select! {
            () = state.push.notified() => {
                for (channel, active) in [(deltas_channel, &state.deltas_active), ("books5", &state.depth_active)] {
                    if active.load(Ordering::SeqCst) {
                        let frame = book_frame(channel != "books", 0, channel).to_string();
                        if let Some(frame) = filter_frame(&frame, &state)
                            && socket.send(Message::Text(frame.into())).await.is_err()
                        { return; }
                    }
                }
            }
            message = socket.recv() => {
                let Some(Ok(Message::Text(text))) = message else {
                    break;
                };

                if text == "ping" {
                    if socket.send(Message::Text("pong".into())).await.is_err() {
                        break;
                    }
                    continue;
                }
                let request: Value = serde_json::from_str(&text).unwrap();
                let op = request["op"].as_str().unwrap();
                for arg in request["args"].as_array().unwrap() {
                    let ack = json!({"event": op, "connId": "mock", "arg": arg});
                    if socket.send(Message::Text(ack.to_string().into())).await.is_err() {
                        return;
                    }

                    let channel = arg["channel"].as_str().unwrap();
                    if !matches!(channel, "books" | "books5" | "sprd-books5") {
                        continue;
                    }

                    if channel == "sprd-books5" {
                        deltas_channel = "sprd-books5";
                        assert_eq!(arg["sprdId"], "BTC-USDT_BTC-USDT-SWAP");
                        assert!(arg.get("instId").is_none());
                    }

                    if channel == "books5" {
                        state.depth_active.store(op == "subscribe", Ordering::SeqCst);
                    } else {
                        state.deltas_active.store(op == "subscribe", Ordering::SeqCst);
                    }

                    if op == "unsubscribe" {
                        state.unsubscriptions.fetch_add(1, Ordering::SeqCst);
                    }

                    if op != "subscribe" {
                        continue;
                    }
                    state.subscriptions.fetch_add(1, Ordering::SeqCst);
                    let frame = if state.reject.load(Ordering::SeqCst) {
                        json!({"event": "error", "code": "60018", "msg": "Channel does not exist", "arg": arg}).to_string()
                    } else {
                        book_frame(true, state.subscriptions.load(Ordering::SeqCst), channel).to_string()
                    };

                    if let Some(frame) = filter_frame(&frame, &state)
                        && socket.send(Message::Text(frame.into())).await.is_err()
                    {
                        return;
                    }

                    if state.late_snapshot.load(Ordering::SeqCst)
                        && socket.send(Message::Text(book_frame(true, state.subscriptions.load(Ordering::SeqCst), channel).to_string().into())).await.is_err()
                    {
                        return;
                    }
                }
            }
        }
    }
}

struct BookClient {
    client: OKXDataClient,
    events: tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    registry: SocketReconnectRegistry,
    wire: Arc<BookWire>,
    business: Arc<BookWire>,
    server: tokio::task::JoinHandle<()>,
    books: HashMap<InstrumentId, OrderBook>,
    snapshots: HashMap<InstrumentId, usize>,
}

impl BookClient {
    async fn connect(snapshot_timeout: u64) -> Self {
        let wire = Arc::new(BookWire::default());
        let business = Arc::new(BookWire::default());

        let router = Router::new()
            .route("/ws", get(upgrade))
            .route("/business", get(upgrade).with_state(Arc::clone(&business)))
            .route(
                "/api/v5/public/instruments",
                get(|| async {
                    axum::Json(
                        serde_json::from_str::<Value>(include_str!(
                            "../../test_data/http_get_instruments_spot.json"
                        ))
                        .unwrap(),
                    )
                }),
            )
            .route(
                "/api/v5/sprd/spreads",
                get(|| async {
                    axum::Json(
                        serde_json::from_str::<Value>(include_str!(
                            "../../test_data/http_get_spreads.json"
                        ))
                        .unwrap(),
                    )
                }),
            )
            .with_state(Arc::clone(&wire));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let registry = SocketReconnectRegistry::default();

        let config = OKXDataClientConfig {
            instrument_types: vec![OKXInstrumentType::Spot],
            load_spreads: true,
            base_url_http: Some(format!("http://{addr}")),
            base_url_ws_public: Some(format!("ws://{addr}/ws")),
            base_url_ws_business: Some(format!("ws://{addr}/business")),
            update_instruments_interval_mins: 0,
            book_stale_check_interval_secs: 0,
            book_snapshot_timeout_secs: snapshot_timeout,
            ..OKXDataClientConfig::default()
        };

        let mut client = registry.scope(|| OKXDataClient::new(*OKX_CLIENT_ID, config).unwrap());
        client.connect().await.unwrap();

        Self {
            client,
            events,
            registry,
            wire,
            business,
            server,
            books: HashMap::new(),
            snapshots: HashMap::new(),
        }
    }

    fn subscribe(&mut self, instrument_id: InstrumentId) {
        self.client
            .subscribe_book_deltas(SubscribeBookDeltas::new(
                instrument_id,
                BookType::L2_MBP,
                Some(*OKX_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                true,
                None,
                None,
            ))
            .unwrap();
        self.books
            .entry(instrument_id)
            .or_insert_with(|| OrderBook::new(instrument_id, BookType::L2_MBP));
    }

    fn unsubscribe(&mut self, instrument_id: InstrumentId) {
        self.client
            .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
                instrument_id,
                Some(*OKX_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
    }

    fn reconnect(&self, endpoint: &str) {
        let handle = self
            .registry
            .handle(*OKX_CLIENT_ID, Ustr::from(endpoint))
            .unwrap();
        assert_eq!(
            handle.request_reconnect(),
            ReconnectRequestOutcome::Accepted
        );
    }

    async fn snapshots(&mut self, instruments: &[InstrumentId], count: usize) {
        tokio::time::timeout(Duration::from_secs(75), async {
            while instruments
                .iter()
                .any(|id| self.snapshots.get(id).copied().unwrap_or(0) < count)
            {
                let event = self.events.recv().await.expect("data event channel");
                self.apply(event);
            }
        })
        .await
        .expect("accepted snapshots for every subscribed instrument");
    }

    fn apply(&mut self, event: DataEvent) {
        if let DataEvent::Data(Data::BookDeltas(deltas)) = event {
            let snapshot = deltas
                .deltas
                .first()
                .is_some_and(|delta| RecordFlag::F_SNAPSHOT.matches(delta.flags));

            if snapshot {
                *self.snapshots.entry(deltas.instrument_id).or_default() += 1;
            }

            let book = self
                .books
                .get_mut(&deltas.instrument_id)
                .expect("subscribed instrument");
            book.apply_deltas(&deltas).unwrap();
            let bid = book.best_bid_price().expect("nonempty bids");
            let ask = book.best_ask_price().expect("nonempty asks");
            assert!(
                bid < ask,
                "crossed book for {}: {bid} >= {ask}",
                deltas.instrument_id
            );
        }
    }

    async fn stop(mut self) {
        tokio::time::timeout(Duration::from_secs(10), self.client.disconnect())
            .await
            .expect("bounded disconnect")
            .unwrap();
        assert!(self.client.is_disconnected());
        self.server.abort();
    }
}

#[rstest]
#[case::snapshot_deadline(1)]
#[case::disabled_deadline(0)]
#[tokio::test]
async fn recovery_survives_reconnect_with_snapshot_pending(#[case] timeout: u64) {
    let mut session = BookClient::connect(timeout).await;
    let id = InstrumentId::from("BTC-USD.OKX");
    session.subscribe(id);
    session.snapshots(&[id], 1).await;
    session.wire.drop_snapshots.store(1, Ordering::SeqCst);
    session.wire.corrupt_updates.store(1, Ordering::SeqCst);
    session.wire.push.notify_one();
    wait_until_async(
        || async { session.wire.dropped.load(Ordering::SeqCst) == 1 },
        Duration::from_secs(5),
    )
    .await;
    session.reconnect(PUBLIC_ENDPOINT);
    session.snapshots(&[id], 2).await;
    assert_eq!(session.wire.connections.load(Ordering::SeqCst), 2);
    assert_eq!(session.wire.gaps.load(Ordering::SeqCst), 1);
    assert_eq!(session.wire.subscriptions.load(Ordering::SeqCst), 3);
    session.stop().await;
}

#[rstest]
#[case::snapshot_deadline(1)]
#[case::disabled_deadline(0)]
#[tokio::test]
async fn unsubscribe_during_recovery_does_not_replay_book(#[case] timeout: u64) {
    let mut session = BookClient::connect(timeout).await;
    let id = InstrumentId::from("BTC-USD.OKX");
    session.subscribe(id);
    session.snapshots(&[id], 1).await;
    session.wire.drop_snapshots.store(1, Ordering::SeqCst);
    session.wire.corrupt_updates.store(1, Ordering::SeqCst);
    session.wire.push.notify_one();
    wait_until_async(
        || async { session.wire.dropped.load(Ordering::SeqCst) == 1 },
        Duration::from_secs(5),
    )
    .await;
    session.unsubscribe(id);
    wait_until_async(
        || async { session.wire.unsubscriptions.load(Ordering::SeqCst) == 2 },
        Duration::from_secs(5),
    )
    .await;
    session.reconnect(PUBLIC_ENDPOINT);
    wait_until_async(
        || async { session.wire.connections.load(Ordering::SeqCst) == 2 },
        Duration::from_secs(5),
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), session.events.recv())
            .await
            .is_err()
    );
    assert_eq!(session.wire.subscriptions.load(Ordering::SeqCst), 2);
    session.subscribe(id);
    session.snapshots(&[id], 2).await;
    assert_eq!(session.wire.subscriptions.load(Ordering::SeqCst), 3);
    session.stop().await;
}

// A rejected replacement stays owned by recovery, so a late snapshot restores the book
#[tokio::test]
async fn permanent_rejection_accepts_late_snapshot_without_reconnect() {
    let mut session = BookClient::connect(1).await;
    let id = InstrumentId::from("BTC-USD.OKX");
    session.subscribe(id);
    session.snapshots(&[id], 1).await;
    session.wire.reject.store(true, Ordering::SeqCst);
    session.wire.late_snapshot.store(true, Ordering::SeqCst);
    session.wire.corrupt_updates.store(1, Ordering::SeqCst);
    session.wire.push.notify_one();

    session.snapshots(&[id], 2).await;

    assert_eq!(session.wire.subscriptions.load(Ordering::SeqCst), 2);
    assert_eq!(session.wire.connections.load(Ordering::SeqCst), 1);
    assert_eq!(session.snapshots[&id], 2);
    session.stop().await;
}

#[tokio::test]
async fn spread_recovery_retries_missing_snapshot_on_business_socket() {
    let mut session = BookClient::connect(1).await;
    let id = InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX");
    session.subscribe(id);
    session.snapshots(&[id], 1).await;
    session.business.drop_snapshots.store(2, Ordering::SeqCst);
    let handle = session
        .registry
        .handle(*OKX_CLIENT_ID, Ustr::from(BUSINESS_ENDPOINT))
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        ReconnectRequestOutcome::Accepted
    );
    session.snapshots(&[id], 2).await;

    assert_eq!(session.business.connections.load(Ordering::SeqCst), 2);
    assert_eq!(session.business.subscriptions.load(Ordering::SeqCst), 4);
    assert_eq!(session.business.unsubscriptions.load(Ordering::SeqCst), 2);
    assert_eq!(session.business.dropped.load(Ordering::SeqCst), 2);
    assert_eq!(session.wire.connections.load(Ordering::SeqCst), 1);
    assert_eq!(session.wire.subscriptions.load(Ordering::SeqCst), 0);
    assert_eq!(session.snapshots[&id], 2);
    let book = &session.books[&id];
    assert_eq!(
        book.bids_as_map(None).into_iter().collect::<Vec<_>>(),
        (0..5)
            .map(|n| (Decimal::from(8_800 - n), Decimal::ONE))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        book.asks_as_map(None).into_iter().collect::<Vec<_>>(),
        (0..5)
            .map(|n| (Decimal::from(8_900 + n), Decimal::ONE))
            .collect::<Vec<_>>()
    );
    session.stop().await;
}

#[rstest]
#[case::public(false)]
#[case::business(true)]
#[tokio::test]
async fn reconnect_deadline_recovers_only_missing_snapshot(
    #[case] spread: bool,
    #[values(0, 1)] missing: usize,
) {
    let mut session = BookClient::connect(1).await;

    let (id, wire, endpoint) = if spread {
        (
            InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX"),
            Arc::clone(&session.business),
            BUSINESS_ENDPOINT,
        )
    } else {
        (
            InstrumentId::from("BTC-USD.OKX"),
            Arc::clone(&session.wire),
            PUBLIC_ENDPOINT,
        )
    };

    session.subscribe(id);
    session.snapshots(&[id], 1).await;
    wire.drop_snapshots.store(missing, Ordering::SeqCst);

    session.reconnect(endpoint);
    session.snapshots(&[id], 2).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1200), session.events.recv())
            .await
            .is_err()
    );

    assert_eq!(wire.connections.load(Ordering::SeqCst), 2);
    assert_eq!(wire.dropped.load(Ordering::SeqCst), missing);
    assert_eq!(wire.subscriptions.load(Ordering::SeqCst), 2 + missing);
    assert_eq!(wire.unsubscriptions.load(Ordering::SeqCst), missing);
    assert_eq!(session.snapshots[&id], 2);
    session.stop().await;
}

#[rstest]
#[case::public(false, 1)]
#[case::business(true, 0)]
#[tokio::test]
async fn reconnect_with_unrepresentable_timeout_restores_book(
    #[case] spread: bool,
    #[case] recoveries: usize,
) {
    let mut session = BookClient::connect(u64::MAX).await;

    let (id, wire, endpoint) = if spread {
        (
            InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX"),
            Arc::clone(&session.business),
            BUSINESS_ENDPOINT,
        )
    } else {
        (
            InstrumentId::from("BTC-USD.OKX"),
            Arc::clone(&session.wire),
            PUBLIC_ENDPOINT,
        )
    };

    session.subscribe(id);
    session.snapshots(&[id], 1).await;
    session.reconnect(endpoint);
    session.snapshots(&[id], 2).await;
    wire.drop_snapshots.store(1, Ordering::SeqCst);
    session.reconnect(endpoint);
    wait_until_async(
        || async { wire.dropped.load(Ordering::SeqCst) == 1 },
        Duration::from_secs(5),
    )
    .await;

    // The next incremental update asks for recovery; a spread update is itself a snapshot
    wire.push.notify_one();
    session.snapshots(&[id], 3).await;

    assert_eq!(wire.connections.load(Ordering::SeqCst), 3);
    assert_eq!(wire.subscriptions.load(Ordering::SeqCst), 3 + recoveries);
    assert_eq!(wire.unsubscriptions.load(Ordering::SeqCst), recoveries);
    session.stop().await;
}

#[rstest]
#[case::public(false)]
#[case::business(true)]
#[tokio::test]
async fn initial_snapshot_loss_recovers_without_reconnect(#[case] spread: bool) {
    let mut session = BookClient::connect(1).await;

    let (id, wire) = if spread {
        (
            InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX"),
            Arc::clone(&session.business),
        )
    } else {
        (InstrumentId::from("BTC-USD.OKX"), Arc::clone(&session.wire))
    };

    wire.drop_snapshots.store(1, Ordering::SeqCst);
    session.subscribe(id);
    session.snapshots(&[id], 1).await;
    assert_eq!(wire.connections.load(Ordering::SeqCst), 1);
    assert_eq!(wire.subscriptions.load(Ordering::SeqCst), 2);
    assert_eq!(wire.unsubscriptions.load(Ordering::SeqCst), 1);
    assert_eq!(wire.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(session.snapshots[&id], 1);
    assert_eq!(
        session.books[&id].best_bid_price().unwrap().as_decimal(),
        Decimal::from(8600)
    );
    assert_eq!(
        session.books[&id].best_ask_price().unwrap().as_decimal(),
        Decimal::from(8700)
    );
    session.stop().await;
}

#[rstest]
#[case::public(false)]
#[case::business(true)]
#[tokio::test]
async fn initial_snapshot_wait_cancels_on_unsubscribe_and_resubscribe(#[case] spread: bool) {
    let mut session = BookClient::connect(1).await;

    let (id, wire) = if spread {
        (
            InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX"),
            Arc::clone(&session.business),
        )
    } else {
        (InstrumentId::from("BTC-USD.OKX"), Arc::clone(&session.wire))
    };

    wire.drop_snapshots.store(1, Ordering::SeqCst);
    session.subscribe(id);
    wait_until_async(
        || async { wire.dropped.load(Ordering::SeqCst) == 1 },
        Duration::from_secs(3),
    )
    .await;
    session.unsubscribe(id);
    wait_until_async(
        || async { wire.unsubscriptions.load(Ordering::SeqCst) == 1 },
        Duration::from_secs(3),
    )
    .await;
    session.subscribe(id);
    session.snapshots(&[id], 1).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1200), session.events.recv())
            .await
            .is_err()
    );
    assert_eq!(wire.connections.load(Ordering::SeqCst), 1);
    assert_eq!(wire.subscriptions.load(Ordering::SeqCst), 2);
    assert_eq!(wire.unsubscriptions.load(Ordering::SeqCst), 1);
    assert_eq!(wire.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(session.snapshots[&id], 1);
    session.stop().await;
}

#[rstest]
#[case::public(false, 10)]
#[case::public_disabled(false, 0)]
#[case::business(true, 10)]
#[case::business_disabled(true, 0)]
#[tokio::test]
async fn book_resubscribe_preserves_wire_order_and_replay(
    #[case] spread: bool,
    #[case] timeout: u64,
) {
    let mut session = BookClient::connect(timeout).await;

    let (id, wire, endpoint) = if spread {
        (
            InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX"),
            Arc::clone(&session.business),
            BUSINESS_ENDPOINT,
        )
    } else {
        (
            InstrumentId::from("BTC-USD.OKX"),
            Arc::clone(&session.wire),
            PUBLIC_ENDPOINT,
        )
    };

    session.subscribe(id);
    session.snapshots(&[id], 1).await;

    // Run both calls on a worker that can schedule the newest task first
    session = get_runtime()
        .spawn(async move {
            session.unsubscribe(id);
            session.subscribe(id);
            session
        })
        .await
        .unwrap();

    for generation in 2..=3 {
        if generation == 3 {
            session.reconnect(endpoint);
        }

        session.snapshots(&[id], generation).await;
        assert_eq!(wire.connections.load(Ordering::SeqCst), generation - 1);
        assert_eq!(wire.subscriptions.load(Ordering::SeqCst), generation);
        assert_eq!(wire.unsubscriptions.load(Ordering::SeqCst), 1);
        assert!(wire.deltas_active.load(Ordering::SeqCst));

        wire.push.notify_one();
        let event = tokio::time::timeout(Duration::from_secs(3), session.events.recv())
            .await
            .unwrap()
            .unwrap();

        let DataEvent::Data(Data::BookDeltas(deltas)) = event else {
            panic!("expected book deltas after resubscription");
        };

        assert_eq!(deltas.instrument_id, id);
        assert_eq!(deltas.sequence, if spread { 123_456 } else { 123_457 });
        assert_eq!(
            RecordFlag::F_SNAPSHOT.matches(deltas.deltas[0].flags),
            spread
        );
    }

    session.stop().await;
}

#[rstest]
#[case::public(false)]
#[case::business(true)]
#[tokio::test]
async fn initial_snapshot_disabled_deadline_waits_without_recovery(#[case] spread: bool) {
    let mut session = BookClient::connect(0).await;

    let (id, wire) = if spread {
        (
            InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX"),
            Arc::clone(&session.business),
        )
    } else {
        (InstrumentId::from("BTC-USD.OKX"), Arc::clone(&session.wire))
    };

    wire.drop_snapshots.store(1, Ordering::SeqCst);
    session.subscribe(id);
    wait_until_async(
        || async { wire.dropped.load(Ordering::SeqCst) == 1 },
        Duration::from_secs(3),
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1200), async {
            while let Some(event) = session.events.recv().await {
                if matches!(event, DataEvent::Data(Data::BookDeltas(_))) {
                    return;
                }
            }
        })
        .await
        .is_err()
    );
    assert_eq!(wire.connections.load(Ordering::SeqCst), 1);
    assert_eq!(wire.subscriptions.load(Ordering::SeqCst), 1);
    assert_eq!(wire.unsubscriptions.load(Ordering::SeqCst), 0);
    assert_eq!(wire.dropped.load(Ordering::SeqCst), 1);
    session.stop().await;
}

#[rstest]
#[case::public(false)]
#[case::business(true)]
#[tokio::test]
async fn initial_snapshot_arrival_cancels_deadline(#[case] spread: bool) {
    let mut session = BookClient::connect(1).await;

    let (id, wire) = if spread {
        (
            InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX"),
            Arc::clone(&session.business),
        )
    } else {
        (InstrumentId::from("BTC-USD.OKX"), Arc::clone(&session.wire))
    };

    session.subscribe(id);
    session.snapshots(&[id], 1).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1200), session.events.recv())
            .await
            .is_err()
    );
    assert_eq!(wire.connections.load(Ordering::SeqCst), 1);
    assert_eq!(wire.subscriptions.load(Ordering::SeqCst), 1);
    assert_eq!(wire.unsubscriptions.load(Ordering::SeqCst), 0);
    assert_eq!(session.snapshots[&id], 1);
    session.stop().await;
}

#[rstest]
#[case::depth_first(true, true)]
#[case::deltas_first(false, true)]
#[case::remove_depth_first(true, false)]
#[case::remove_depth_after_deltas_first(false, false)]
#[tokio::test]
async fn depth_and_deltas_use_independent_feeds(
    #[case] depth_first: bool,
    #[case] remove_deltas: bool,
) {
    let mut session = BookClient::connect(0).await;
    let id = InstrumentId::from("BTC-USD.OKX");

    let subscribe_depth = || {
        SubscribeBookDepth::new(
            id,
            BookType::L2_MBP,
            Some(*OKX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            std::num::NonZeroUsize::new(2),
            true,
            None,
            None,
        )
    };

    if depth_first {
        session
            .client
            .subscribe_book_depth(subscribe_depth())
            .unwrap();
    }

    session.subscribe(id);
    if !depth_first {
        session
            .client
            .subscribe_book_depth(subscribe_depth())
            .unwrap();
    }

    let mut depth = None;
    let mut deltas = None;
    while depth.is_none() || deltas.is_none() {
        match tokio::time::timeout(Duration::from_secs(3), session.events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            DataEvent::Data(Data::BookDepth(value)) => depth = Some(value),
            DataEvent::Data(Data::BookDeltas(value)) => deltas = Some(value),
            DataEvent::Data(Data::Instrument(_)) => {}
            other => panic!("unexpected event: {other:?}"),
        }
    }

    let depth = depth.unwrap();
    assert_eq!(deltas.unwrap().sequence, 123_456);
    assert_eq!(depth.bids.len(), 2);
    assert_eq!(depth.asks.len(), 2);
    assert_eq!(depth.sequence, 123_456);
    assert_eq!(depth.bid_counts.as_slice(), &[12, 1]);
    assert_eq!(depth.ask_counts.as_slice(), &[13, 2]);
    assert_eq!(session.wire.subscriptions.load(Ordering::SeqCst), 2);
    assert_eq!(session.wire.unsubscriptions.load(Ordering::SeqCst), 0);

    let mut oversized = subscribe_depth();
    oversized.depth = std::num::NonZeroUsize::new(6);
    assert!(session.client.subscribe_book_depth(oversized).is_err());
    let mut different = subscribe_depth();
    different.depth = std::num::NonZeroUsize::new(3);
    assert!(session.client.subscribe_book_depth(different).is_err());
    let mut conflict = subscribe_depth();
    let params = Params::new([("rpi".to_string(), json!(true))].into());
    conflict.params = Some(params);
    assert!(session.client.subscribe_book_depth(conflict).is_err());

    let unsubscribe_depth = || {
        UnsubscribeBookDepth::new(
            id,
            Some(*OKX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )
    };

    if remove_deltas {
        session.unsubscribe(id);
    } else {
        session
            .client
            .unsubscribe_book_depth(&unsubscribe_depth())
            .unwrap();
    }

    wait_until_async(
        || async { session.wire.unsubscriptions.load(Ordering::SeqCst) == 1 },
        Duration::from_secs(3),
    )
    .await;
    session.wire.push.notify_one();
    let event = tokio::time::timeout(Duration::from_secs(3), session.events.recv())
        .await
        .unwrap()
        .unwrap();

    if remove_deltas {
        let DataEvent::Data(Data::BookDepth(updated)) = event else {
            panic!("expected native depth");
        };

        assert_eq!(
            updated
                .bids
                .iter()
                .map(|order| order.price)
                .collect::<Vec<_>>(),
            vec![Price::from("8400"), Price::from("8399")]
        );
        assert_eq!(
            updated
                .asks
                .iter()
                .map(|order| order.price)
                .collect::<Vec<_>>(),
            vec![Price::from("8500"), Price::from("8501")]
        );
        assert_eq!(updated.bid_counts.as_slice(), &[12, 1]);
        assert_eq!(updated.ask_counts.as_slice(), &[13, 2]);
        session
            .client
            .unsubscribe_book_depth(&unsubscribe_depth())
            .unwrap();
    } else {
        let DataEvent::Data(Data::BookDeltas(deltas)) = event else {
            panic!("expected retained deltas");
        };

        assert_eq!(deltas.sequence, 123_457);
        session.unsubscribe(id);
    }

    wait_until_async(
        || async { session.wire.unsubscriptions.load(Ordering::SeqCst) == 2 },
        Duration::from_secs(3),
    )
    .await;
    assert_eq!(session.wire.subscriptions.load(Ordering::SeqCst), 2);
    session.stop().await;
}

#[rstest]
#[tokio::test]
async fn native_depth_resubscribes_after_reconnect() {
    let mut session = BookClient::connect(0).await;
    let id = InstrumentId::from("BTC-USD.OKX");
    session
        .client
        .subscribe_book_depth(SubscribeBookDepth::new(
            id,
            BookType::L2_MBP,
            Some(*OKX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap();

    for generation in 1..=2 {
        let depth = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(DataEvent::Data(Data::BookDepth(depth))) = session.events.recv().await {
                    break depth;
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(depth.instrument_id, id);
        assert_eq!(depth.sequence, 123_456);
        assert_eq!(depth.ts_event, UnixNanos::from(1_597_026_383_085_000_000));
        assert_eq!(depth.bids.len(), 5);
        assert_eq!(depth.asks.len(), 5);
        assert_eq!(
            depth
                .bids
                .iter()
                .map(|order| order.price)
                .collect::<Vec<_>>(),
            (0..5)
                .map(|level| Price::from((8_400 + generation * 100 - level).to_string().as_str()))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            depth
                .asks
                .iter()
                .map(|order| order.price)
                .collect::<Vec<_>>(),
            (0..5)
                .map(|level| Price::from((8_500 + generation * 100 + level).to_string().as_str()))
                .collect::<Vec<_>>()
        );
        assert_eq!(depth.bid_counts.as_slice(), &[12, 1, 1, 1, 1]);
        assert_eq!(depth.ask_counts.as_slice(), &[13, 2, 1, 1, 1]);

        if generation == 1 {
            session.reconnect(PUBLIC_ENDPOINT);
        }
    }

    assert_eq!(session.wire.connections.load(Ordering::SeqCst), 2);
    assert_eq!(session.wire.subscriptions.load(Ordering::SeqCst), 2);
    session.stop().await;
}

#[rstest]
#[case::depth_first_remove_depth(true, true)]
#[case::depth_first_remove_deltas(true, false)]
#[case::deltas_first_remove_depth(false, true)]
#[case::deltas_first_remove_deltas(false, false)]
#[tokio::test]
async fn spread_depth_and_deltas_keep_shared_feed_until_last_unsubscribe(
    #[case] depth_first: bool,
    #[case] remove_depth: bool,
) {
    let mut session = BookClient::connect(0).await;
    let id = InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX");

    let depth_command = SubscribeBookDepth::new(
        id,
        BookType::L2_MBP,
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        std::num::NonZeroUsize::new(5),
        false,
        None,
        None,
    );

    if depth_first {
        session.client.subscribe_book_depth(depth_command).unwrap();
        session.subscribe(id);
    } else {
        session.subscribe(id);
        session.client.subscribe_book_depth(depth_command).unwrap();
    }

    let mut initial_depth = None;
    let mut initial_deltas = None;
    while initial_depth.is_none() || initial_deltas.is_none() {
        match tokio::time::timeout(Duration::from_secs(3), session.events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            DataEvent::Data(Data::BookDepth(depth)) => initial_depth = Some(depth),
            DataEvent::Data(Data::BookDeltas(deltas)) => initial_deltas = Some(deltas),
            DataEvent::Data(Data::Instrument(_)) => {}
            other => panic!("unexpected event: {other:?}"),
        }
    }

    let initial_depth = initial_depth.unwrap();
    let mut book = OrderBook::new(id, BookType::L2_MBP);
    book.apply_deltas(&initial_deltas.unwrap()).unwrap();
    let mut expected = OrderBook::new(id, BookType::L2_MBP);
    expected.apply_depth(&initial_depth).unwrap();
    assert_eq!(book.bids_as_map(None), expected.bids_as_map(None));
    assert_eq!(book.asks_as_map(None), expected.asks_as_map(None));
    assert_eq!(initial_depth.bid_counts.as_slice(), &[0; 5]);
    assert_eq!(initial_depth.ask_counts.as_slice(), &[0; 5]);
    assert_eq!(session.business.subscriptions.load(Ordering::SeqCst), 1);

    let unsubscribe_depth = UnsubscribeBookDepth::new(
        id,
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    if remove_depth {
        session
            .client
            .unsubscribe_book_depth(&unsubscribe_depth)
            .unwrap();
    } else {
        session.unsubscribe(id);
    }

    session.business.push.notify_one();
    let retained = tokio::time::timeout(Duration::from_secs(3), session.events.recv())
        .await
        .unwrap()
        .unwrap();

    match retained {
        DataEvent::Data(Data::BookDeltas(deltas)) if remove_depth => {
            book.apply_deltas(&deltas).unwrap();
        }
        DataEvent::Data(Data::BookDepth(depth)) if !remove_depth => {
            book.apply_depth(&depth).unwrap();
        }
        other => panic!("expected retained book source: {other:?}"),
    }

    assert!(
        session.events.try_recv().is_err(),
        "unexpected extra book event"
    );
    assert_eq!(book.best_bid_price(), Some(Price::from("8400")));
    assert_eq!(book.best_ask_price(), Some(Price::from("8500")));
    assert_eq!(session.business.subscriptions.load(Ordering::SeqCst), 1);
    assert_eq!(session.business.unsubscriptions.load(Ordering::SeqCst), 0);

    if remove_depth {
        session.unsubscribe(id);
    } else {
        session
            .client
            .unsubscribe_book_depth(&unsubscribe_depth)
            .unwrap();
    }

    wait_until_async(
        || async { session.business.unsubscriptions.load(Ordering::SeqCst) == 1 },
        Duration::from_secs(3),
    )
    .await;
    session.stop().await;
}
