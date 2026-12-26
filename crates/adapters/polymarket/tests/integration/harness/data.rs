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

//! Scripted Gamma, CLOB, and WebSocket mock harness for Polymarket data-client integration tests.

use std::{collections::VecDeque, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    extract::{
        RawQuery, State,
        ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::get,
};
use futures_util::StreamExt;
use jiff::{SignedDuration, Timestamp, tz::Offset};
use nautilus_common::{
    clients::DataClient,
    live::runner::replace_data_event_sender,
    messages::{
        DataEvent,
        data::{SubscribeInstrumentClose, SubscribeInstrumentStatus, SubscribeQuotes},
    },
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::identifiers::InstrumentId;
use nautilus_network::{retry::RetryConfig, websocket::TransportBackend};
use nautilus_polymarket::{
    common::consts::{POLYMARKET_CLIENT_ID, POLYMARKET_VENUE, WS_DEFAULT_SUBSCRIPTIONS},
    config::PolymarketDataClientConfig,
    data::PolymarketDataClient,
    http::{
        clob::PolymarketClobPublicClient, data_api::PolymarketDataApiHttpClient,
        gamma::PolymarketGammaHttpClient,
    },
    websocket::{
        messages::{MarketWsMessage, PolymarketBookLevel, PolymarketBookSnapshot},
        pool::PolymarketMarketConnectionPool,
    },
};
use parking_lot::Mutex;
use serde_json::{Value, from_str, json, to_value};
use ustr::Ustr;

pub(crate) const TEST_CONDITION_ID: &str =
    "0x78443f961b9a65869dcb39359de9960165c7e5cbad0904eac7f29cd77872a63b";
pub(crate) const TEST_TOKEN_ID_YES: &str =
    "104239898038807136052399800151408521467737075933964991162589336683346093173875";
pub(crate) const TEST_TOKEN_ID_NO: &str =
    "71183960810705820955071415844881728181970340514894896943812046065452395013351";

pub(crate) fn fixture_instrument_id(condition_id: &str, token_id: &str) -> InstrumentId {
    InstrumentId::from(format!("{condition_id}-{token_id}.POLYMARKET").as_str())
}

pub(crate) fn fixture_yes_instrument_id() -> InstrumentId {
    fixture_instrument_id(TEST_CONDITION_ID, TEST_TOKEN_ID_YES)
}

pub(crate) fn fixture_no_instrument_id() -> InstrumentId {
    fixture_instrument_id(TEST_CONDITION_ID, TEST_TOKEN_ID_NO)
}

pub(crate) fn gamma_market_expired_fixture_value() -> Value {
    from_str(include_str!("../../../test_data/gamma_market.json"))
        .expect("valid gamma_market fixture")
}

pub(crate) fn gamma_market_recheck_fixture_value() -> Value {
    let mut market = gamma_market_expired_fixture_value();
    let future_date = Offset::UTC
        .to_datetime(Timestamp::now() + SignedDuration::from_hours(24 * 365))
        .date();
    let end_date = format!("{}T00:00:00Z", future_date.strftime("%Y-%m-%d"));
    let end_date_iso = end_date[..10].to_string();
    market["endDate"] = Value::String(end_date.clone());
    market["endDateIso"] = Value::String(end_date_iso);
    market["closed"] = Value::Bool(false);
    market["active"] = Value::Bool(true);
    market["acceptingOrders"] = Value::Bool(true);

    if let Some(events) = market.get_mut("events").and_then(Value::as_array_mut) {
        for event in events {
            if let Some(event_obj) = event.as_object_mut() {
                event_obj.insert("endDate".to_string(), Value::String(end_date.clone()));
            }
        }
    }

    market
}

pub(crate) fn clob_book_response_value(token_id: &str) -> Value {
    json!({
        "market": TEST_CONDITION_ID,
        "asset_id": token_id,
        "hash": "0xabc123",
        "timestamp": "1703875200000",
        "bids": [{"price": "0.49", "size": "100.00"}],
        "asks": [{"price": "0.51", "size": "120.00"}],
    })
}

pub(crate) fn make_book_ws_value(condition_id: &str, asset_id: &str) -> Value {
    make_book_ws_value_with_bids(
        condition_id,
        asset_id,
        vec![PolymarketBookLevel {
            price: "0.49".to_string(),
            size: "100.0".to_string(),
        }],
    )
}

pub(crate) fn make_ask_only_book_ws_value(condition_id: &str, asset_id: &str) -> Value {
    make_book_ws_value_with_bids(condition_id, asset_id, vec![])
}

fn make_book_ws_value_with_bids(
    condition_id: &str,
    asset_id: &str,
    bids: Vec<PolymarketBookLevel>,
) -> Value {
    to_value(MarketWsMessage::Book(PolymarketBookSnapshot {
        market: Ustr::from(condition_id),
        asset_id: Ustr::from(asset_id),
        bids,
        asks: vec![PolymarketBookLevel {
            price: "0.51".to_string(),
            size: "120.0".to_string(),
        }],
        timestamp: "1703875200000".to_string(),
        hash: Some("0xabc123".to_string()),
        epoch: None,
        seq: None,
        min_order_size: None,
        tick_size: None,
        neg_risk: None,
        last_trade_price: None,
        version: None,
    }))
    .expect("valid Book ws json")
}

fn query_param(raw_query: Option<String>, key: &str) -> Option<String> {
    raw_query.and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find_map(|(k, v)| if k == key { Some(v.into_owned()) } else { None })
    })
}

pub(crate) async fn collect_events_until(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    timeout: Duration,
    done: impl Fn(&[DataEvent]) -> bool,
) -> Vec<DataEvent> {
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;

    while !done(&events) {
        let now = tokio::time::Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        assert!(
            !remaining.is_zero(),
            "timed out waiting for expected data events; received {} event(s)",
            events.len()
        );

        let next = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for data event")
            .expect("data event channel closed unexpectedly");
        events.push(next);
    }

    events
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AutoLoadQuery {
    pub(crate) condition_ids: Option<String>,
    pub(crate) closed: Option<String>,
}

#[derive(Clone)]
pub(crate) struct ScriptedAutoLoadReply {
    status: StatusCode,
    body: Option<Value>,
}

impl ScriptedAutoLoadReply {
    pub(crate) fn ok(body: Value) -> Self {
        Self {
            status: StatusCode::OK,
            body: Some(body),
        }
    }

    fn into_response(self) -> Response {
        match self.body {
            Some(body) => (self.status, Json(body)).into_response(),
            None => self.status.into_response(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ScriptedAutoLoadServerState {
    pub(crate) queries: Arc<Mutex<Vec<AutoLoadQuery>>>,
    pub(crate) open_replies: Arc<Mutex<VecDeque<ScriptedAutoLoadReply>>>,
    pub(crate) closed_replies: Arc<Mutex<VecDeque<ScriptedAutoLoadReply>>>,
    pub(crate) market_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
    pub(crate) ws_reply_on_subscribe: Arc<Mutex<Option<Value>>>,
}

impl ScriptedAutoLoadServerState {
    pub(crate) fn new(
        open_replies: Vec<ScriptedAutoLoadReply>,
        closed_replies: Vec<ScriptedAutoLoadReply>,
    ) -> Self {
        Self {
            queries: Arc::new(Mutex::new(Vec::new())),
            open_replies: Arc::new(Mutex::new(open_replies.into())),
            closed_replies: Arc::new(Mutex::new(closed_replies.into())),
            market_payloads: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            ws_reply_on_subscribe: Arc::new(Mutex::new(None)),
        }
    }
}

async fn record_json_ws_payloads(
    mut socket: WebSocket,
    payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
    reply_on_subscribe: Arc<Mutex<Option<Value>>>,
) {
    while let Some(Ok(message)) = socket.next().await {
        match message {
            AxumWsMessage::Text(text) if text.as_str() == "PING" => {
                if socket
                    .send(AxumWsMessage::Text("PONG".into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            AxumWsMessage::Text(text) => {
                if let Ok(value) = from_str::<Value>(&text) {
                    payloads.lock().await.push(value.clone());

                    let is_subscribe = value
                        .get("assets_ids")
                        .and_then(Value::as_array)
                        .is_some_and(|assets| !assets.is_empty())
                        && value.get("operation").and_then(Value::as_str) != Some("unsubscribe");

                    if is_subscribe {
                        let reply = reply_on_subscribe.lock().take();
                        if let Some(reply) = reply {
                            let _ = socket
                                .send(AxumWsMessage::Text(reply.to_string().into()))
                                .await;
                        }
                    }
                }
            }
            AxumWsMessage::Ping(data) => {
                let _ = socket.send(AxumWsMessage::Pong(data)).await;
            }
            AxumWsMessage::Close(_) => break,
            _ => {}
        }
    }
}

fn next_scripted_auto_load_reply(
    state: &ScriptedAutoLoadServerState,
    raw_query: Option<String>,
) -> Response {
    let closed = query_param(raw_query.clone(), "closed");

    let query = AutoLoadQuery {
        condition_ids: query_param(raw_query, "condition_ids"),
        closed: closed.clone(),
    };

    state.queries.lock().push(query);
    let reply = if closed.as_deref() == Some("true") {
        state.closed_replies.lock().pop_front()
    } else {
        state.open_replies.lock().pop_front()
    };

    match reply {
        Some(reply) => reply.into_response(),
        None => Json(json!([])).into_response(),
    }
}

async fn handle_scripted_auto_load_markets(
    State(state): State<ScriptedAutoLoadServerState>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    next_scripted_auto_load_reply(&state, raw_query)
}

async fn handle_scripted_auto_load_markets_keyset(
    State(state): State<ScriptedAutoLoadServerState>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let closed = query_param(raw_query.clone(), "closed");

    let query = AutoLoadQuery {
        condition_ids: query_param(raw_query, "condition_ids"),
        closed: closed.clone(),
    };

    state.queries.lock().push(query);
    let reply = if closed.as_deref() == Some("true") {
        state.closed_replies.lock().pop_front()
    } else {
        state.open_replies.lock().pop_front()
    };

    match reply {
        Some(reply) => match reply.body {
            Some(body) => (reply.status, Json(json!({ "markets": body }))).into_response(),
            None => reply.status.into_response(),
        },
        None => Json(json!({ "markets": [] })).into_response(),
    }
}

async fn handle_clob_book(RawQuery(raw_query): RawQuery) -> Response {
    let token_id = query_param(raw_query, "token_id").unwrap_or_default();
    Json(clob_book_response_value(&token_id)).into_response()
}

async fn handle_scripted_auto_load_market_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<ScriptedAutoLoadServerState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| {
        record_json_ws_payloads(socket, state.market_payloads, state.ws_reply_on_subscribe)
    })
}

pub(crate) async fn start_scripted_auto_load_test_server(
    state: ScriptedAutoLoadServerState,
) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind failed");
    let addr = listener.local_addr().expect("local_addr failed");

    let router = Router::new()
        .route("/markets", get(handle_scripted_auto_load_markets))
        .route(
            "/markets/keyset",
            get(handle_scripted_auto_load_markets_keyset),
        )
        .route("/book", get(handle_clob_book))
        .route("/ws/market", get(handle_scripted_auto_load_market_upgrade))
        .with_state(state);

    tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") });
    addr
}

pub(crate) fn create_test_client(
    addr: SocketAddr,
    mut config: PolymarketDataClientConfig,
) -> (
    PolymarketDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let base_url = format!("http://{addr}");
    let gamma = PolymarketGammaHttpClient::new(Some(base_url.clone()), 5, RetryConfig::default())
        .expect("gamma client");
    let clob_public =
        PolymarketClobPublicClient::new(Some(base_url.clone()), 5).expect("clob client");
    let data_api =
        PolymarketDataApiHttpClient::new(Some(base_url.clone()), 5).expect("data api client");

    let ws_client = PolymarketMarketConnectionPool::new(
        Some(format!("ws://{addr}/ws/market")),
        config.subscribe_new_markets,
        TransportBackend::default(),
        WS_DEFAULT_SUBSCRIPTIONS,
    );

    config.base_url_http = Some(base_url.clone());
    config.base_url_ws = Some(format!("ws://{addr}/ws"));
    config.base_url_gamma = Some(base_url.clone());
    config.base_url_data_api = Some(base_url);
    config.resolve_poll_enabled = false;

    let client = PolymarketDataClient::new(
        *POLYMARKET_CLIENT_ID,
        config,
        gamma,
        clob_public,
        data_api,
        ws_client,
    )
    .expect("data client");

    (client, rx)
}

pub(crate) fn fast_auto_load_config(max_retries: u32) -> PolymarketDataClientConfig {
    PolymarketDataClientConfig {
        auto_load_debounce_ms: 0,
        auto_load_max_retries: max_retries,
        auto_load_retry_delay_initial_secs: 0.0,
        auto_load_retry_delay_max_secs: 0.0,
        ..PolymarketDataClientConfig::default()
    }
}

pub(crate) fn subscribe_quotes(client: &mut PolymarketDataClient, instrument_id: InstrumentId) {
    client
        .subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(client.client_id()),
            Some(*POLYMARKET_VENUE),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_quotes should succeed");
}

pub(crate) fn subscribe_test_resolution(
    client: &mut PolymarketDataClient,
    instrument_id: InstrumentId,
) {
    client
        .subscribe_instrument_status(SubscribeInstrumentStatus::new(
            instrument_id,
            Some(client.client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_instrument_status should succeed");
    client
        .subscribe_instrument_close(SubscribeInstrumentClose::new(
            instrument_id,
            Some(client.client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_instrument_close should succeed");
}
