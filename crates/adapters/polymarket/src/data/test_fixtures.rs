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

//! Shared test fixtures and mock HTTP/WebSocket servers for Polymarket data-client tests.

use std::{
    cell::RefCell,
    collections::VecDeque,
    net::SocketAddr,
    ops::{Deref, DerefMut},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Duration as StdDuration},
};

use ahash::AHashMap;
use axum::{
    Router,
    extract::{
        Path, RawQuery, State,
        ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::get,
};
use dashmap::DashMap;
use futures_util::StreamExt;
use indexmap::IndexMap;
use jiff::{SignedDuration, Timestamp, tz::Offset};
use nautilus_common::{
    clients::DataClient,
    live::runner::replace_data_event_sender,
    messages::{
        DataEvent, DataResponse,
        data::{RequestInstrument, SubscribeInstrumentClose, SubscribeInstrumentStatus},
    },
    testing::wait_until_async,
};
use nautilus_core::{
    AtomicMap, Params, UUID4, UnixNanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::task::TaskGroup;
use nautilus_model::{
    data::{Data as NautilusData, OrderBookDeltas, QuoteTick},
    identifiers::{InstrumentId, Symbol},
    instruments::{Instrument, InstrumentAny, stubs::binary_option},
    types::{Currency, Price, Quantity},
};
use nautilus_network::{retry::RetryConfig, websocket::TransportBackend};
use nautilus_testkit::events::collect_data_events_until_response;
use parking_lot::Mutex;
use serde_json::Value;
use ustr::Ustr;

use super::{
    PolymarketDataClient,
    dispatch::{WsMessageContext, handle_market_message},
    instruments::cache_instrument_unchecked,
};
use crate::{
    common::{consts::POLYMARKET_CLIENT_ID, enums::PolymarketOrderSide},
    config::PolymarketDataClientConfig,
    http::{
        clob::PolymarketClobPublicClient, data_api::PolymarketDataApiHttpClient,
        gamma::PolymarketGammaHttpClient,
    },
    resolve::ResolveWatchlist,
    websocket::{
        messages::{
            MarketWsMessage, PolymarketBestBidAsk, PolymarketBookLevel, PolymarketBookSnapshot,
            PolymarketMarketResolved, PolymarketNewMarket, PolymarketQuote, PolymarketQuotes,
            PolymarketTickSizeChange,
        },
        pool::PolymarketMarketConnectionPool,
    },
};

pub(super) fn is_resolve_response(event: &DataEvent) -> bool {
    matches!(event, DataEvent::Response(DataResponse::Data(_)))
}

pub(super) type CacheProbe = Arc<dyn Fn() -> bool + Send + Sync>;

pub(super) struct TestWsContext {
    pub(super) ctx: WsMessageContext,
    pub(super) task_group: Option<TaskGroup>,
    pub(super) _ws_rx:
        Option<tokio::sync::mpsc::UnboundedReceiver<crate::websocket::handler::HandlerCommand>>,
}

impl Deref for TestWsContext {
    type Target = WsMessageContext;

    fn deref(&self) -> &Self::Target {
        &self.ctx
    }
}

impl DerefMut for TestWsContext {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.ctx
    }
}

impl TestWsContext {
    pub(super) async fn wait_for_tasks(&self) {
        wait_until_async(
            || async { self.task_group.as_ref().is_none_or(TaskGroup::all_finished) },
            StdDuration::from_secs(2),
        )
        .await;
    }
}

pub(super) async fn record_json_ws_payloads(
    mut socket: WebSocket,
    received_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
) {
    while let Some(result) = socket.next().await {
        let Ok(message) = result else { break };
        match message {
            AxumWsMessage::Text(text) => {
                let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                received_payloads.lock().await.push(payload);
            }
            AxumWsMessage::Ping(data) => {
                if socket.send(AxumWsMessage::Pong(data)).await.is_err() {
                    break;
                }
            }
            AxumWsMessage::Close(_) => break,
            _ => {}
        }
    }
}

pub(super) fn count_instrument_close_events(events: &[DataEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentClose(_))))
        .count()
}

pub(super) async fn collect_events_until<F>(
    data_rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    timeout: StdDuration,
    mut done: F,
) -> Vec<DataEvent>
where
    F: FnMut(&[DataEvent]) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let mut events = Vec::new();

    loop {
        while let Ok(event) = data_rx.try_recv() {
            events.push(event);
        }

        if done(&events) || tokio::time::Instant::now() >= deadline {
            break;
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }

        let wait_for = remaining.min(StdDuration::from_millis(100));
        if let Ok(Some(event)) = tokio::time::timeout(wait_for, data_rx.recv()).await {
            events.push(event);
        }
    }

    events
}

pub(super) fn stub_instrument(
    raw_symbol: &str,
    price_increment: Price,
    size_increment: Quantity,
) -> InstrumentAny {
    let mut binary = binary_option();
    binary.info = Some(Params::new(IndexMap::from([(
        "market_version".into(),
        serde_json::json!("v1"),
    )])));
    binary.id = InstrumentId::from(format!("{raw_symbol}.POLYMARKET").as_str());
    binary.raw_symbol = Symbol::new(raw_symbol);
    binary.currency = Currency::pUSD();
    binary.activation_ns = UnixNanos::default();
    binary.expiration_ns = UnixNanos::from(u64::MAX);
    binary.price_precision = price_increment.precision;
    binary.size_precision = size_increment.precision;
    binary.price_increment = price_increment;
    binary.size_increment = size_increment;
    InstrumentAny::BinaryOption(binary)
}

pub(super) fn make_ws_ctx_with_gamma_base_url(
    gamma_base_url: &str,
) -> (
    TestWsContext,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (data_tx, data_rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();

    let gamma_client = PolymarketGammaHttpClient::new(
        Some(gamma_base_url.to_string()),
        2,
        RetryConfig {
            max_retries: 0,
            initial_delay_ms: 1,
            max_delay_ms: 1,
            backoff_factor: 1.0,
            jitter_ms: 0,
            operation_timeout_ms: Some(2_000),
            immediate_first: true,
            max_elapsed_ms: Some(2_000),
        },
    )
    .expect("gamma client");

    let default_config = PolymarketDataClientConfig::default();
    let tasks = TaskGroup::new();
    let task_spawner = tasks.spawner().expect("open task group");
    let (ws_tx, ws_rx) = tokio::sync::mpsc::unbounded_channel();
    let ws = crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(ws_tx, &[]);

    let instruments = Arc::new(AtomicMap::new());
    let watchlist = Arc::new(ResolveWatchlist::default());
    let owner_lock = Arc::new(Mutex::new(()));
    let deferred_resolutions = Arc::new(AtomicMap::new());

    let subscriptions = crate::data::DataSubscriptions::new(
        instruments.clone(),
        watchlist.clone(),
        deferred_resolutions.clone(),
        owner_lock.clone(),
        ws,
        false,
    );

    let ctx = WsMessageContext {
        clock: get_atomic_clock_realtime(),
        data_sender: data_tx.clone().into(),
        instruments,
        instrument_update_state: subscriptions.instrument_update_state.clone(),
        trade_id_suffixes: RefCell::default(),
        subscriptions,
        gamma_client,
        clob_client: PolymarketClobPublicClient::new(Some(gamma_base_url.to_owned()), 2).unwrap(),
        filters: vec![],
        resolve_poll_watchlist: watchlist,
        resolve_watch_apply_mutex: owner_lock,
        pending_resolutions: Arc::new(DashMap::new()),
        deferred_resolutions,
        book_snapshot_timeout: Duration::from_secs(10),
        new_market_inflight_keys: Arc::new(DashMap::new()),
        new_market_fetch_semaphore: Arc::new(tokio::sync::Semaphore::new(
            default_config.new_market_fetch_max_concurrency,
        )),
        tasks: task_spawner.clone(),
        polybolt_feed: crate::polybolt::PolymarketPolyBoltFeed::new(
            "ws://localhost/polybolt".to_string(),
            TransportBackend::default(),
            get_atomic_clock_realtime(),
            data_tx.into(),
        ),
        new_market_filter: None,
        drop_quotes_missing_side: default_config.drop_quotes_missing_side,
        compute_effective_deltas: default_config.compute_effective_deltas,
        cancellation_token: task_spawner.cancellation_token(),
    };

    (
        TestWsContext {
            ctx,
            task_group: Some(tasks),
            _ws_rx: Some(ws_rx),
        },
        data_rx,
    )
}

pub(super) fn make_ws_ctx() -> (
    TestWsContext,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    make_ws_ctx_with_gamma_base_url("http://localhost")
}

pub(super) fn seed_instrument(
    ctx: &WsMessageContext,
    raw_symbol: &str,
    price_increment: Price,
    size_increment: Quantity,
) -> InstrumentAny {
    let inst = stub_instrument(raw_symbol, price_increment, size_increment);
    cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &inst);
    inst
}

#[derive(Clone, Copy, Default)]
pub(super) struct SeedInstrumentContext<'a> {
    pub(super) market_slug: Option<&'a str>,
    pub(super) market_id: Option<&'a str>,
    pub(super) condition_id: Option<&'a str>,
    pub(super) min_order_size: Option<&'a str>,
    pub(super) neg_risk: Option<bool>,
    pub(super) expiration_ns: Option<UnixNanos>,
    pub(super) market_closed: Option<bool>,
}

pub(super) fn seed_instrument_with_context(
    ctx: &WsMessageContext,
    raw_symbol: &str,
    price_increment: Price,
    size_increment: Quantity,
    seed_ctx: SeedInstrumentContext<'_>,
) -> InstrumentAny {
    let mut inst = stub_instrument(raw_symbol, price_increment, size_increment);
    if let InstrumentAny::BinaryOption(ref mut binary) = inst {
        if let Some(expiration_ns) = seed_ctx.expiration_ns {
            binary.expiration_ns = expiration_ns;
        }

        let mut info = IndexMap::from([(
            "token_id".to_string(),
            serde_json::Value::String(raw_symbol.to_string()),
        )]);

        info.insert("market_version".into(), serde_json::json!("v1"));
        if let Some(market_slug) = seed_ctx.market_slug {
            info.insert(
                "market_slug".to_string(),
                serde_json::Value::String(market_slug.to_string()),
            );
        }

        if let Some(market_id) = seed_ctx.market_id {
            info.insert(
                "market_id".to_string(),
                serde_json::Value::String(market_id.to_string()),
            );
        }

        if let Some(condition_id) = seed_ctx.condition_id {
            info.insert(
                "condition_id".to_string(),
                serde_json::Value::String(condition_id.to_string()),
            );
        }

        if let Some(min_order_size) = seed_ctx.min_order_size {
            info.insert(
                "min_order_size".to_string(),
                serde_json::Value::String(min_order_size.to_string()),
            );
        }

        if let Some(neg_risk) = seed_ctx.neg_risk {
            info.insert("neg_risk".to_string(), neg_risk.into());
        }

        if let Some(closed) = seed_ctx.market_closed {
            info.insert("closed".to_string(), closed.into());
        }

        binary.info = Some(Params::new(info));
    }

    cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &inst);
    inst
}

pub(super) fn make_client_ws_ctx(client: &PolymarketDataClient) -> TestWsContext {
    let ctx = WsMessageContext {
        subscriptions: client.subscriptions.clone(),
        clock: client.clock,
        data_sender: client.data_sender.clone(),
        instruments: client.instruments.clone(),
        instrument_update_state: client.instrument_update_state.clone(),
        trade_id_suffixes: RefCell::default(),
        clob_client: client.clob_public_client.clone(),
        gamma_client: client.provider.http_client().clone(),
        filters: client.provider.filters(),
        resolve_poll_watchlist: client.resolve_poll_watchlist.clone(),
        resolve_watch_apply_mutex: client.resolve_watch_apply_mutex.clone(),
        pending_resolutions: client.pending_resolutions.clone(),
        deferred_resolutions: client.deferred_resolutions.clone(),
        book_snapshot_timeout: Duration::from_secs(client.config.book_snapshot_timeout_secs),
        new_market_inflight_keys: client.new_market_inflight_keys.clone(),
        new_market_fetch_semaphore: client.new_market_fetch_semaphore.clone(),
        tasks: client.tasks.spawner().expect("task spawner"),
        polybolt_feed: client.polybolt_feed.clone(),
        new_market_filter: client.config.new_market_filter.clone(),
        drop_quotes_missing_side: client.config.drop_quotes_missing_side,
        compute_effective_deltas: client.config.compute_effective_deltas,
        cancellation_token: client.cancellation_token.clone(),
    };

    TestWsContext {
        ctx,
        task_group: None,
        _ws_rx: None,
    }
}

pub(super) fn make_new_market(slug: &str, active: bool) -> MarketWsMessage {
    make_new_market_with_ids(
        slug,
        &format!("cond-{slug}"),
        &format!("cond-{slug}"),
        active,
    )
}

pub(super) fn make_new_market_with_condition(
    slug: &str,
    condition_id: &str,
    active: bool,
) -> MarketWsMessage {
    make_new_market_with_ids(slug, condition_id, condition_id, active)
}

pub(super) fn make_new_market_with_ids(
    slug: &str,
    market: &str,
    condition_id: &str,
    active: bool,
) -> MarketWsMessage {
    MarketWsMessage::NewMarket(Box::new(PolymarketNewMarket {
        id: format!("id-{slug}"),
        question: format!("Will {slug} settle true?"),
        market: Ustr::from(market),
        slug: slug.to_string(),
        description: format!("desc-{slug}"),
        assets_ids: vec![format!("yes-{slug}"), format!("no-{slug}")],
        outcomes: vec!["Yes".to_string(), "No".to_string()],
        timestamp: "1700000003000".to_string(),
        tags: vec![],
        condition_id: condition_id.to_string(),
        active,
        clob_token_ids: vec![format!("yes-{slug}"), format!("no-{slug}")],
        order_price_min_tick_size: None,
        group_item_title: None,
        event_message: None,
        sports_market_type: None,
        line: None,
        game_start_time: None,
        taker_base_fee: None,
        fees_enabled: None,
        fee_schedule: None,
    }))
}

pub(super) fn gamma_market_expired_fixture_value() -> Value {
    serde_json::from_str(include_str!("../../test_data/gamma_market.json"))
        .expect("gamma market fixture json")
}

pub(super) fn gamma_market_future_closed_fixture_value() -> Value {
    let mut value = gamma_market_recheck_fixture_value();
    value["closed"] = Value::Bool(true);
    value
}

pub(super) fn gamma_market_recheck_fixture_value() -> Value {
    let mut value = gamma_market_expired_fixture_value();
    let future_date = Offset::UTC
        .to_datetime(Timestamp::now() + SignedDuration::from_hours(24 * 365))
        .date();
    let end_date = format!("{}T00:00:00Z", future_date.strftime("%Y-%m-%d"));
    if let Some(root) = value.as_object_mut() {
        root.insert("endDate".to_string(), Value::String(end_date.clone()));
        root.insert(
            "endDateIso".to_string(),
            Value::String(end_date[..10].to_string()),
        );

        if let Some(events) = root.get_mut("events").and_then(Value::as_array_mut) {
            for event in events {
                if let Some(event_obj) = event.as_object_mut() {
                    event_obj.insert("endDate".to_string(), Value::String(end_date.clone()));
                }
            }
        }
    }

    value
}

pub(super) const TEST_CONDITION_ID: &str =
    "0x78443f961b9a65869dcb39359de9960165c7e5cbad0904eac7f29cd77872a63b";

pub(super) const TEST_TOKEN_ID_YES: &str =
    "104239898038807136052399800151408521467737075933964991162589336683346093173875";

pub(super) const TEST_TOKEN_ID_NO: &str =
    "71183960810705820955071415844881728181970340514894896943812046065452395013351";

pub(super) fn fixture_yes_instrument_id() -> InstrumentId {
    InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID_YES}.POLYMARKET").as_str())
}

pub(super) fn fixture_no_instrument_id() -> InstrumentId {
    InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID_NO}.POLYMARKET").as_str())
}

pub(super) fn fixture_instrument_id(condition_id: &str, token_id: &str) -> InstrumentId {
    InstrumentId::from(format!("{condition_id}-{token_id}.POLYMARKET").as_str())
}

pub(super) fn instrument_from_gamma_fixture(value: Value) -> InstrumentAny {
    instruments_from_gamma_fixture(value)
        .into_iter()
        .next()
        .expect("fixture instrument")
}

pub(super) fn instruments_from_gamma_fixture(value: Value) -> Vec<InstrumentAny> {
    let market = serde_json::from_value(value).expect("gamma market fixture");
    let definitions = crate::http::parse::parse_gamma_market(&market).expect("parse fixture");
    definitions
        .iter()
        .map(|definition| {
            crate::http::parse::create_instrument_from_def(definition, UnixNanos::default())
                .expect("create fixture instrument")
        })
        .collect()
}

pub(super) fn query_param(raw_query: Option<String>, key: &str) -> Option<String> {
    let raw = raw_query?;
    raw.split('&').find_map(|pair| {
        let mut parts = pair.splitn(2, '=');
        let pair_key = parts.next().unwrap_or("");
        if pair_key != key {
            return None;
        }

        Some(parts.next().unwrap_or("").to_string())
    })
}

pub(super) const RECOVERY_BOOK_TIMESTAMP: &str = "1800000001000";

pub(super) async fn gamma_recovery_market_client(
    markets: impl IntoIterator<Item = Value>,
    clob: Router,
) -> (
    PolymarketDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let replies = markets
        .into_iter()
        .map(|market| ScriptedAutoLoadReply::ok(serde_json::json!([market])))
        .collect();
    let addr =
        start_scripted_auto_load_test_server(ScriptedAutoLoadServerState::new(replies, vec![]))
            .await;
    let (mut client, rx) = create_test_client(addr);
    client.clock = Box::leak(Box::new(AtomicTime::new(
        false,
        UnixNanos::from(1_800_000_000_000_000_000),
    )));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    client.clob_public_client =
        PolymarketClobPublicClient::new(Some(format!("http://{addr}")), 2).unwrap();

    tokio::spawn(async move { axum::serve(listener, clob).await.unwrap() }); // tokio-import-ok
    (client, rx)
}

pub(super) async fn gamma_recovery_client(
    ticks: &[f64],
    clob: Router,
) -> (
    PolymarketDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let markets = ticks.iter().map(|tick| {
        let mut market = gamma_market_recheck_fixture_value();
        market["orderPriceMinTickSize"] = serde_json::json!(tick);
        market
    });

    gamma_recovery_market_client(markets, clob).await
}

pub(super) async fn request_fixture_tick(
    client: &PolymarketDataClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> Price {
    let id = fixture_yes_instrument_id();
    let request_id = request_fixture_instrument(client, id);
    let events =
        collect_data_events_until_response(rx, request_id, StdDuration::from_secs(3)).await;

    let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
        panic!("expected instrument response");
    };

    let tick = response.data.price_increment();
    assert_eq!(client.instruments.load()[&id].price_increment(), tick);
    tick
}

pub(super) fn request_fixture_instrument(client: &PolymarketDataClient, id: InstrumentId) -> UUID4 {
    let request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            id,
            None,
            None,
            Some(client.client_id),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    request_id
}

pub(super) fn make_market_resolved(
    condition_id: &str,
    winner_asset_id: &str,
    loser_asset_id: &str,
) -> MarketWsMessage {
    MarketWsMessage::MarketResolved(PolymarketMarketResolved {
        id: "resolved-1".to_string(),
        market: Ustr::from(condition_id),
        assets_ids: vec![winner_asset_id.to_string(), loser_asset_id.to_string()],
        winning_asset_id: winner_asset_id.to_string(),
        winning_outcome: if condition_id == TEST_CONDITION_ID {
            "Up"
        } else {
            "Yes"
        }
        .to_string(),
        timestamp: "1700000004000".to_string(),
        tags: vec![],
    })
}

pub(super) fn make_gamma_market_value_with_outcome_prices(
    condition_id: &str,
    clob_token_ids: &str,
    outcome_prices: Option<&str>,
    closed: Option<bool>,
    accepting_orders: Option<bool>,
) -> Value {
    let mut value = serde_json::json!({
        "id": "1557558",
        "conditionId": condition_id,
        "questionID": "0xquestion",
        "version": "v1",
        "clobTokenIds": clob_token_ids,
        "outcomes": "[\"Yes\",\"No\"]",
        "question": "Will test pass?",
        "description": null,
        "startDate": null,
        "endDate": null,
        "active": false,
        "closed": closed,
        "acceptingOrders": accepting_orders,
        "enableOrderBook": false,
        "slug": "test-market",
        "events": []
    });

    if let Some(outcome_prices) = outcome_prices {
        value["outcomePrices"] = serde_json::Value::String(outcome_prices.to_string());
    }

    value
}

pub(super) fn make_clob_market_value(
    condition_id: &str,
    winner_token_id: &str,
    loser_token_id: &str,
    closed: bool,
) -> Value {
    serde_json::json!({
        "version": "v1",
        "condition_id": condition_id,
        "closed": closed,
        "tokens": [
            {"token_id": winner_token_id, "outcome": "Yes", "winner": true},
            {"token_id": loser_token_id, "outcome": "No", "winner": false}
        ]
    })
}

#[derive(Clone, Default)]
pub(super) struct TestServerState {
    pub(super) gamma_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    pub(super) clob_market_by_condition: Arc<tokio::sync::Mutex<AHashMap<String, Value>>>,
    pub(super) clob_requests: Arc<AtomicUsize>,
    pub(super) market_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
    pub(super) market_cache_probe: Arc<Mutex<Option<CacheProbe>>>,
    pub(super) market_cache_at_connect: Arc<Mutex<Vec<bool>>>,
    pub(super) resolution_on_subscribe: Arc<Mutex<Option<Value>>>,
}

async fn handle_gamma_markets(State(state): State<TestServerState>) -> Json<Value> {
    let body = state
        .gamma_response
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| serde_json::json!([]));
    Json(body)
}

async fn handle_gamma_markets_keyset(State(state): State<TestServerState>) -> Json<Value> {
    let Json(markets) = handle_gamma_markets(State(state)).await;
    Json(serde_json::json!({"markets": markets}))
}

async fn handle_clob_market(
    State(state): State<TestServerState>,
    Path(condition_id): Path<String>,
) -> (StatusCode, Json<Value>) {
    state.clob_requests.fetch_add(1, Ordering::Relaxed);
    let body = state.clob_market_by_condition.lock().await;
    if let Some(value) = body.get(&condition_id) {
        (StatusCode::OK, Json(value.clone()))
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error":"market not found"})),
        )
    }
}

async fn handle_market_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<TestServerState>,
) -> axum::response::Response {
    let cache_probe = state.market_cache_probe.lock().clone();
    if let Some(cache_probe) = cache_probe {
        state.market_cache_at_connect.lock().push(cache_probe());
    }

    ws.on_upgrade(move |mut socket| async move {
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
                    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };

                    let resolution = state.resolution_on_subscribe.lock().clone();
                    let delivers_resolution = payload["custom_feature_enabled"] == true
                        && payload["operation"] != "unsubscribe"
                        && payload["assets_ids"]
                            .as_array()
                            .is_some_and(|ids| ids.iter().any(|id| id == TEST_TOKEN_ID_YES));
                    state.market_payloads.lock().await.push(payload);

                    if delivers_resolution
                        && let Some(resolution) = resolution
                        && socket
                            .send(AxumWsMessage::Text(resolution.to_string().into()))
                            .await
                            .is_err()
                    {
                        break;
                    }
                }
                AxumWsMessage::Ping(data) => {
                    if socket.send(AxumWsMessage::Pong(data)).await.is_err() {
                        break;
                    }
                }
                AxumWsMessage::Close(_) => break,
                _ => {}
            }
        }
    })
}

pub(super) async fn start_mock_server(state: TestServerState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind failed");
    let addr = listener.local_addr().expect("local_addr");
    let router = Router::new()
        .route("/markets", get(handle_gamma_markets))
        .route("/markets/keyset", get(handle_gamma_markets_keyset))
        .route("/markets/{condition_id}", get(handle_clob_market))
        .route("/ws/market", get(handle_market_upgrade))
        .with_state(state);

    tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") }); // tokio-import-ok
    addr
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ExpiredAutoLoadQuery {
    pub(super) condition_ids: Option<String>,
    pub(super) closed: Option<String>,
}

#[derive(Clone)]
pub(super) struct ScriptedAutoLoadReply {
    status: StatusCode,
    body: Value,
    delay: Duration,
    release: Option<Arc<tokio::sync::Semaphore>>,
}

impl ScriptedAutoLoadReply {
    pub(super) fn ok(body: Value) -> Self {
        Self {
            status: StatusCode::OK,
            body,
            delay: Duration::ZERO,
            release: None,
        }
    }

    pub(super) fn failed() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: serde_json::json!({"error": "probe failed"}),
            delay: Duration::ZERO,
            release: None,
        }
    }

    pub(super) fn delayed(body: Value, delay: Duration) -> Self {
        Self {
            status: StatusCode::OK,
            body,
            delay,
            release: None,
        }
    }

    pub(super) fn gated(body: Value, release: Arc<tokio::sync::Semaphore>) -> Self {
        Self {
            status: StatusCode::OK,
            body,
            delay: Duration::ZERO,
            release: Some(release),
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct ScriptedAutoLoadServerState {
    pub(super) queries: Arc<Mutex<Vec<ExpiredAutoLoadQuery>>>,
    pub(super) open_replies: Arc<Mutex<VecDeque<ScriptedAutoLoadReply>>>,
    pub(super) closed_replies: Arc<Mutex<VecDeque<ScriptedAutoLoadReply>>>,
    pub(super) market_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
    pub(super) completed_replies: Arc<AtomicUsize>,
}

impl ScriptedAutoLoadServerState {
    pub(super) fn new(
        open_replies: Vec<ScriptedAutoLoadReply>,
        closed_replies: Vec<ScriptedAutoLoadReply>,
    ) -> Self {
        Self {
            queries: Arc::new(Mutex::new(Vec::new())),
            open_replies: Arc::new(Mutex::new(open_replies.into())),
            closed_replies: Arc::new(Mutex::new(closed_replies.into())),
            market_payloads: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            completed_replies: Arc::new(AtomicUsize::new(0)),
        }
    }
}

async fn next_scripted_auto_load_reply(
    raw_query: Option<String>,
    state: &ScriptedAutoLoadServerState,
) -> ScriptedAutoLoadReply {
    let condition_ids = query_param(raw_query.clone(), "condition_ids");
    let closed = query_param(raw_query, "closed");
    state.queries.lock().push(ExpiredAutoLoadQuery {
        condition_ids,
        closed: closed.clone(),
    });

    let replies = if closed.as_deref() == Some("true") {
        &state.closed_replies
    } else {
        &state.open_replies
    };

    replies
        .lock()
        .pop_front()
        .unwrap_or_else(|| ScriptedAutoLoadReply::ok(serde_json::json!([])))
}

async fn handle_scripted_auto_load_markets(
    RawQuery(raw_query): RawQuery,
    State(state): State<ScriptedAutoLoadServerState>,
) -> Response {
    let reply = next_scripted_auto_load_reply(raw_query, &state).await;
    if !reply.delay.is_zero() {
        tokio::time::sleep(reply.delay).await;
    }

    if let Some(release) = reply.release {
        release
            .acquire()
            .await
            .expect("scripted reply release")
            .forget();
    }

    state.completed_replies.fetch_add(1, Ordering::SeqCst);

    (reply.status, Json(reply.body)).into_response()
}

async fn handle_scripted_auto_load_markets_keyset(
    RawQuery(raw_query): RawQuery,
    State(state): State<ScriptedAutoLoadServerState>,
) -> Response {
    let reply = next_scripted_auto_load_reply(raw_query, &state).await;
    if !reply.delay.is_zero() {
        tokio::time::sleep(reply.delay).await;
    }

    if let Some(release) = reply.release {
        release
            .acquire()
            .await
            .expect("scripted reply release")
            .forget();
    }

    state.completed_replies.fetch_add(1, Ordering::SeqCst);

    let body = serde_json::json!({"markets": reply.body});
    (reply.status, Json(body)).into_response()
}

async fn handle_scripted_auto_load_market_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<ScriptedAutoLoadServerState>,
) -> Response {
    ws.on_upgrade(move |socket| record_json_ws_payloads(socket, state.market_payloads))
}

pub(super) async fn start_scripted_auto_load_test_server(
    state: ScriptedAutoLoadServerState,
) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind failed");
    let addr = listener.local_addr().expect("local_addr");
    let router = Router::new()
        .route("/markets", get(handle_scripted_auto_load_markets))
        .route(
            "/markets/keyset",
            get(handle_scripted_auto_load_markets_keyset),
        )
        .route("/ws/market", get(handle_scripted_auto_load_market_upgrade))
        .with_state(state);

    tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") }); // tokio-import-ok
    addr
}

pub(super) fn create_test_client(
    addr: SocketAddr,
) -> (
    PolymarketDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    create_test_client_with_new_markets(addr, false)
}

pub(super) fn create_test_client_with_new_markets(
    addr: SocketAddr,
    subscribe_new_markets: bool,
) -> (
    PolymarketDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let base_url = format!("http://{addr}");
    let gamma = PolymarketGammaHttpClient::new(Some(base_url), 5, RetryConfig::default())
        .expect("gamma client");
    create_test_client_with_gamma(addr, gamma, subscribe_new_markets)
}

pub(super) fn create_test_client_with_gamma(
    addr: SocketAddr,
    gamma: PolymarketGammaHttpClient,
    subscribe_new_markets: bool,
) -> (
    PolymarketDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let base_url = format!("http://{addr}");
    let clob_public =
        PolymarketClobPublicClient::new(Some(base_url.clone()), 5).expect("clob client");
    let data_api =
        PolymarketDataApiHttpClient::new(Some(base_url.clone()), 5).expect("data api client");

    let ws = PolymarketMarketConnectionPool::new(
        Some(format!("ws://{addr}/ws/market")),
        subscribe_new_markets,
        TransportBackend::default(),
        crate::common::consts::WS_DEFAULT_SUBSCRIPTIONS,
    );

    let config = PolymarketDataClientConfig {
        base_url_http: Some(base_url.clone()),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        base_url_gamma: Some(base_url.clone()),
        base_url_data_api: Some(base_url),
        resolve_poll_enabled: false,
        subscribe_new_markets,
        ..PolymarketDataClientConfig::default()
    };

    let client = PolymarketDataClient::new(
        *POLYMARKET_CLIENT_ID,
        config,
        gamma,
        clob_public,
        data_api,
        ws,
    )
    .unwrap();

    (client, rx)
}

pub(super) fn gated_gamma_client(addr: SocketAddr) -> PolymarketGammaHttpClient {
    PolymarketGammaHttpClient::new(
        Some(format!("http://{addr}")),
        30,
        RetryConfig {
            max_retries: 0,
            ..Default::default()
        },
    )
    .expect("gamma client")
}

pub(super) fn make_local_test_client() -> PolymarketDataClient {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let gamma = PolymarketGammaHttpClient::new(
        Some("http://localhost".to_string()),
        5,
        RetryConfig::default(),
    )
    .expect("gamma client");
    let clob_public = PolymarketClobPublicClient::new(Some("http://localhost".to_string()), 5)
        .expect("clob client");
    let data_api = PolymarketDataApiHttpClient::new(Some("http://localhost".to_string()), 5)
        .expect("data api client");

    let ws = PolymarketMarketConnectionPool::new(
        Some("ws://localhost/ws/market".to_string()),
        false,
        TransportBackend::default(),
        crate::common::consts::WS_DEFAULT_SUBSCRIPTIONS,
    );

    PolymarketDataClient::new(
        *POLYMARKET_CLIENT_ID,
        PolymarketDataClientConfig::default(),
        gamma,
        clob_public,
        data_api,
        ws,
    )
    .unwrap()
}

pub(super) fn subscribe_test_resolution(
    client: &mut PolymarketDataClient,
    instrument_id: InstrumentId,
) {
    client
        .subscribe_instrument_status(SubscribeInstrumentStatus::new(
            instrument_id,
            Some(client.client_id),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client
        .subscribe_instrument_close(SubscribeInstrumentClose::new(
            instrument_id,
            Some(client.client_id),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
}

pub(super) fn level(price: &str, size: &str) -> PolymarketBookLevel {
    PolymarketBookLevel {
        price: price.to_string(),
        size: size.to_string(),
    }
}

pub(super) fn make_snapshot(
    market: &str,
    asset_id: &str,
    prices: &[(&str, &str)],
) -> MarketWsMessage {
    let mid = prices.len() / 2;
    let bids = prices[..mid].iter().map(|(p, s)| level(p, s)).collect();
    let asks = prices[mid..].iter().map(|(p, s)| level(p, s)).collect();
    MarketWsMessage::Book(PolymarketBookSnapshot {
        market: Ustr::from(market),
        asset_id: Ustr::from(asset_id),
        bids,
        asks,
        timestamp: "1700000000000".to_string(),
        hash: None,
        epoch: None,
        seq: None,
        min_order_size: None,
        tick_size: None,
        neg_risk: None,
        last_trade_price: None,
        version: None,
    })
}

pub(super) fn make_tick_snapshot(
    market: &str,
    asset_id: &str,
    tick_size: &str,
    prices: &[(&str, &str)],
) -> MarketWsMessage {
    let MarketWsMessage::Book(mut snapshot) = make_snapshot(market, asset_id, prices) else {
        unreachable!()
    };

    snapshot.tick_size = Some(tick_size.to_string());
    MarketWsMessage::Book(snapshot)
}

pub(super) fn make_tick_change(
    market: &str,
    asset_id: &str,
    old: &str,
    new: &str,
) -> MarketWsMessage {
    make_tick_change_at(market, asset_id, old, new, "1700000001000")
}

pub(super) fn make_tick_change_at(
    market: &str,
    asset_id: &str,
    old: &str,
    new: &str,
    timestamp: &str,
) -> MarketWsMessage {
    MarketWsMessage::TickSizeChange(PolymarketTickSizeChange {
        market: Ustr::from(market),
        asset_id: Ustr::from(asset_id),
        new_tick_size: new.to_string(),
        old_tick_size: old.to_string(),
        timestamp: timestamp.to_string(),
    })
}

pub(super) fn make_price_change(
    market: &str,
    asset_id: &str,
    price: &str,
    size: &str,
) -> MarketWsMessage {
    MarketWsMessage::PriceChange(PolymarketQuotes {
        market: Ustr::from(market),
        price_changes: vec![PolymarketQuote {
            asset_id: Ustr::from(asset_id),
            price: price.to_string(),
            side: PolymarketOrderSide::Buy,
            size: size.to_string(),
            hash: String::new(),
            epoch: None,
            seq: None,
            best_bid: None,
            best_ask: None,
        }],
        timestamp: "1700000002000".to_string(),
    })
}

pub(super) fn make_best_bid_ask(
    market: &str,
    asset_id: &str,
    best_bid: &str,
    best_ask: &str,
) -> MarketWsMessage {
    MarketWsMessage::BestBidAsk(PolymarketBestBidAsk {
        market: Ustr::from(market),
        asset_id: Ustr::from(asset_id),
        best_bid: best_bid.to_string(),
        best_ask: best_ask.to_string(),
        spread: String::new(),
        timestamp: "1700000003000".to_string(),
    })
}

pub(super) fn emitted_quotes(
    data_rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> Vec<QuoteTick> {
    std::iter::from_fn(|| data_rx.try_recv().ok())
        .filter_map(|event| match event {
            DataEvent::Data(NautilusData::Quote(quote)) => Some(quote),
            _ => None,
        })
        .collect()
}

pub(super) fn seed_resolution_instrument(
    ctx: &WsMessageContext,
    asset_id: &str,
    expiration_ns: UnixNanos,
) -> InstrumentAny {
    let mut instrument = stub_instrument(asset_id, Price::from("0.01"), Quantity::from("0.01"));

    let InstrumentAny::BinaryOption(binary) = &mut instrument else {
        unreachable!()
    };

    binary.id = InstrumentId::from(format!("0xCOND-BTC-{asset_id}.POLYMARKET").as_str());
    binary.expiration_ns = expiration_ns;
    binary.info = Some(Params::new(IndexMap::from([
        ("market_version".into(), serde_json::json!("v1")),
        ("condition_id".into(), serde_json::json!("0xCOND-BTC")),
    ])));
    cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &instrument);
    instrument
}

pub(super) fn resolution_context(
    asset_id: &str,
) -> (
    TestWsContext,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    InstrumentId,
) {
    let (ctx, data_rx) = make_ws_ctx();
    let instrument = seed_resolution_instrument(&ctx, asset_id, UnixNanos::from(u64::MAX));
    let instrument_id = instrument.id();
    ctx.subscriptions.active_quote_subs.insert(instrument_id);
    (ctx, data_rx, instrument_id)
}

pub(super) const NEX_EPOCH: &str = "019b1a6e-4c2f-7a3d-8e51-3f9c0b7d2a64";

pub(super) const NEX_NEXT_EPOCH: &str = "019b1a6e-4c2f-7a3d-8e51-3f9c0b7d2a65";

pub(super) fn dispatch_nex(ctx: &WsMessageContext, message: &Value) {
    handle_market_message(MarketWsMessage::parse(&message.to_string()).unwrap(), ctx);
}

pub(super) fn nex_change(asset_id: &str, price: &str, size: &str, side: &str, seq: u64) -> Value {
    serde_json::json!({
        "asset_id": asset_id,
        "price": price,
        "size": size,
        "side": side,
        "hash": "",
        "epoch": NEX_EPOCH,
        "seq": seq,
    })
}

pub(super) fn collect_delta_batches(
    data_rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> Vec<OrderBookDeltas> {
    std::iter::from_fn(|| data_rx.try_recv().ok())
        .filter_map(|event| match event {
            DataEvent::Data(NautilusData::BookDeltas(deltas)) => Some(*deltas),
            _ => None,
        })
        .collect()
}

pub(super) fn integrity_context(
    effective: bool,
) -> (
    TestWsContext,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    InstrumentId,
    PolymarketBookSnapshot,
) {
    let (mut ctx, rx) = make_ws_ctx();
    ctx.compute_effective_deltas = effective;
    let instrument = seed_instrument(
        &ctx,
        "0xINTEGRITY",
        Price::from("0.01"),
        Quantity::from("0.01"),
    );
    let instrument_id = instrument.id();
    ctx.subscriptions.active_delta_subs.insert(instrument_id);

    let mut snapshot = PolymarketBookSnapshot {
        market: Ustr::from("0xMARKET"),
        asset_id: Ustr::from("0xINTEGRITY"),
        bids: vec![level("0.4", "11"), level("0.5", "23")],
        asks: vec![level("0.8", "41"), level("0.7", "37")],
        timestamp: "1700000000000".to_string(),
        hash: None,
        epoch: None,
        seq: None,
        min_order_size: Some("5".to_string()),
        tick_size: Some("0.01".to_string()),
        neg_risk: Some(false),
        last_trade_price: Some("0.080".to_string()),
        version: None,
    };

    hash_snapshot(&mut snapshot);
    handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
    (ctx, rx, instrument_id, snapshot)
}

pub(super) fn hash_snapshot(snapshot: &mut PolymarketBookSnapshot) {
    snapshot.hash = crate::websocket::parse::book_snapshot_hash(snapshot, None, None).unwrap();
}
