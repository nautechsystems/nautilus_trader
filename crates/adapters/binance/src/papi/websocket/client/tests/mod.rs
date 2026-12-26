// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  you may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::Request,
    http::{Method, StatusCode},
    response::IntoResponse,
};
use futures_util::SinkExt;
use nautilus_core::serialization::deserialize_decimal_from_str;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{Message as Frame, handshake::server::Request as UpgradeRequest},
};

use super::*;
use crate::{
    common::{
        consts::BINANCE_API_KEY_HEADER,
        enums::{BinanceEnvironment, BinanceProductType},
    },
    papi::{
        http::models::{BinancePapiBalance, BinancePapiBalanceResponse},
        websocket::messages::BinancePapiEventRoute,
    },
};

const FIXTURES: &str = include_str!("../../../../../test_data/papi/user_data_json/events.json");
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

struct PendingRequest {
    method: Method,
    path: String,
    query: Option<String>,
    api_key: String,
    respond: oneshot::Sender<(StatusCode, Option<Value>)>,
}

impl PendingRequest {
    fn reply(self, status: StatusCode, body: Option<Value>) {
        self.respond.send((status, body)).unwrap();
    }
}

struct LocalVenue {
    requests: mpsc::UnboundedReceiver<PendingRequest>,
    ws_listener: TcpListener,
    rest_task: JoinHandle<()>,
}

impl LocalVenue {
    async fn start() -> (Self, BinancePapiStream, Probe) {
        let (requests_tx, requests) = mpsc::unbounded_channel();

        let app = Router::new().fallback(move |request: Request| {
            let requests = requests_tx.clone();

            async move {
                let (respond, response) = oneshot::channel();
                let api_key = request.headers()[BINANCE_API_KEY_HEADER]
                    .to_str()
                    .unwrap()
                    .to_owned();

                let pending = PendingRequest {
                    method: request.method().clone(),
                    path: request.uri().path().to_owned(),
                    query: request.uri().query().map(String::from),
                    api_key,
                    respond,
                };

                requests.send(pending).unwrap();
                let (status, body) = response
                    .await
                    .unwrap_or((StatusCode::SERVICE_UNAVAILABLE, None));

                match body {
                    Some(body) => (status, Json(body)).into_response(),
                    None => status.into_response(),
                }
            }
        });

        let rest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rest_url = format!("http://{}", rest_listener.local_addr().unwrap());
        let ws_url = format!("ws://{}/pm", ws_listener.local_addr().unwrap());
        let http = BinanceRawPapiHttpClient::new(
            BinanceEnvironment::Live,
            Some("scripted-papi-key".to_owned()),
            Some("scripted-papi-secret".to_owned()),
            Some(rest_url),
            None,
            None,
            None,
        )
        .unwrap();

        let rest_task = tokio::spawn(async { axum::serve(rest_listener, app).await.unwrap() });

        let probe = Probe {
            http: http.clone(),
            fills: AHashSet::new(),
            balances: BTreeMap::new(),
            applied_qty: Decimal::ZERO,
            futures_balance_change: Decimal::ZERO,
            reject_event_time: None,
        };

        let session = BinancePapiStream::new(http, Some(ws_url), None);

        (
            Self {
                requests,
                ws_listener,
                rest_task,
            },
            session,
            probe,
        )
    }

    async fn request(&mut self, method: Method, path: &str) -> PendingRequest {
        let request = wait(self.requests.recv()).await.unwrap();
        assert_eq!(request.method, method);
        assert_eq!(request.path, path);
        assert_eq!(request.api_key, "scripted-papi-key");

        if path == "/papi/v1/listenKey" {
            assert_eq!(request.query, None);
        }

        request
    }

    async fn accept(&mut self, key: &str) -> WebSocketStream<TcpStream> {
        self.request(Method::POST, "/papi/v1/listenKey")
            .await
            .reply(StatusCode::OK, Some(json!({ "listenKey": key })));
        let (stream, _) = wait(self.ws_listener.accept()).await.unwrap();
        stream.set_nodelay(true).unwrap();
        let path = format!("/pm/ws/{key}");
        wait(accept_hdr_async(
            stream,
            |request: &UpgradeRequest, response| {
                assert_eq!(request.uri().path(), path);
                assert_eq!(request.uri().query(), None);
                Ok(response)
            },
        ))
        .await
        .unwrap()
    }

    async fn reply_balances(&mut self) {
        self.request(Method::GET, "/papi/v1/balance").await.reply(
            StatusCode::OK,
            Some(json!([
                {"asset": "USDC", "crossMarginFree": "110.25", "updateTime": 1_800_000_000_000_u64},
                {"asset": "ETH", "crossMarginFree": "2.451", "updateTime": 1_800_000_000_000_u64}
            ])),
        );
    }

    async fn reply_trades(&mut self, trades: Value) {
        self.request(Method::GET, "/papi/v1/um/userTrades")
            .await
            .reply(StatusCode::OK, Some(trades));
    }

    async fn reply_recovery(&mut self) {
        self.reply_balances().await;
        self.reply_trades(json!([])).await;
    }

    async fn renew(&mut self, socket: &mut WebSocketStream<TcpStream>) -> PendingRequest {
        let before_renewal = RENEW_INTERVAL.checked_sub(Duration::from_secs(1)).unwrap();
        advance_clock_while_alive(socket, before_renewal).await;
        advance_clock(Duration::from_secs(2)).await;
        self.request(Method::PUT, "/papi/v1/listenKey").await
    }
}

impl Drop for LocalVenue {
    fn drop(&mut self) {
        self.rest_task.abort();
    }
}

struct Probe {
    http: BinanceRawPapiHttpClient,
    fills: AHashSet<BinancePapiTradeKey>,
    balances: BTreeMap<Ustr, Decimal>,
    applied_qty: Decimal,
    futures_balance_change: Decimal,
    reject_event_time: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecoveryTrade {
    symbol: Ustr,
    order_id: i64,
    id: i64,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    qty: Decimal,
}

#[derive(Debug, PartialEq, Eq)]
enum Notice {
    Gap(BinancePapiStreamGap),
    Ready(Vec<(u64, u64)>),
    Applied(u64, u64, BinancePapiEventRoute),
}

struct Observer {
    probe: Probe,
    notices: mpsc::UnboundedSender<Notice>,
}

impl Observer {
    fn apply_event(&mut self, event: &BinancePapiEvent) {
        if let Some(trade) = event.trade_key() {
            let qty = match event {
                BinancePapiEvent::FuturesOrder(order) => order.order.last_filled_qty,
                BinancePapiEvent::MarginOrder(order) => order.last_filled_qty,
                _ => unreachable!(),
            };

            self.apply_fill(trade, qty);
        }

        match event {
            BinancePapiEvent::MarginAccount(update) => {
                for entry in &update.balances {
                    self.probe.balances.insert(entry.asset, entry.free);
                }
            }
            BinancePapiEvent::FuturesAccount(update) => {
                self.probe.futures_balance_change += update
                    .account
                    .balances
                    .iter()
                    .flatten()
                    .filter_map(|entry| entry.balance_change)
                    .sum::<Decimal>();
            }
            _ => {}
        }
    }

    fn apply_fill(&mut self, trade: BinancePapiTradeKey, qty: Decimal) {
        if self.probe.fills.insert(trade) {
            self.probe.applied_qty += qty;
        }
    }
}

impl BinancePapiStreamConsumer for Observer {
    type Recovery = (Vec<BinancePapiBalance>, Vec<RecoveryTrade>);

    fn invalidate(&mut self, gap: BinancePapiStreamGap) {
        self.notices.send(Notice::Gap(gap)).unwrap();
    }

    async fn recover(&mut self) -> anyhow::Result<Self::Recovery> {
        let response: BinancePapiBalanceResponse = self
            .probe
            .http
            .get::<(), _>("balance", None, true, false)
            .await?;

        let BinancePapiBalanceResponse::List(balances) = response else {
            anyhow::bail!("Expected all balances");
        };

        let params = [("symbol", "ETHUSDC")];
        let trades = self
            .probe
            .http
            .get("um/userTrades", Some(&params), true, false)
            .await?;
        Ok((balances, trades))
    }

    fn reconcile(
        &mut self,
        recovery: Self::Recovery,
        buffered: &[BinancePapiStreamUpdate],
    ) -> anyhow::Result<()> {
        let (balances, trades) = recovery;
        for balance in balances {
            let free = balance.cross_margin_free.unwrap();
            self.probe.balances.insert(balance.asset, free);
        }

        for trade in trades {
            let key = BinancePapiTradeKey {
                product: BinanceProductType::UsdM,
                symbol: trade.symbol,
                order_id: trade.order_id,
                id: trade.id,
            };

            self.apply_fill(key, trade.qty);
        }

        for update in buffered {
            self.apply_event(&update.event);
        }

        let observed = buffered
            .iter()
            .map(|update| (update.generation, update.event.event_time()))
            .collect();
        self.notices.send(Notice::Ready(observed)).unwrap();
        Ok(())
    }

    fn apply(&mut self, update: &BinancePapiStreamUpdate) -> anyhow::Result<()> {
        if self.probe.reject_event_time == Some(update.event.event_time()) {
            self.probe.reject_event_time = None;
            anyhow::bail!("Reject the live update once");
        }

        self.apply_event(&update.event);
        self.notices
            .send(Notice::Applied(
                update.generation,
                update.event.event_time(),
                update.event.route(),
            ))
            .unwrap();
        Ok(())
    }
}

struct RunningStream {
    stop: CancellationToken,
    task: JoinHandle<(BinancePapiStream, Probe, anyhow::Result<()>)>,
    notices: mpsc::UnboundedReceiver<Notice>,
}

impl RunningStream {
    fn start(mut session: BinancePapiStream, probe: Probe) -> Self {
        let (notices_tx, notices) = mpsc::unbounded_channel();
        let stop = CancellationToken::new();
        let run_stop = stop.clone();

        let task = tokio::spawn(async move {
            let mut consumer = Observer {
                probe,
                notices: notices_tx,
            };

            let result = session.run(&mut consumer, &run_stop).await;
            (session, consumer.probe, result)
        });

        Self {
            stop,
            task,
            notices,
        }
    }

    async fn expect(&mut self, expected: Notice) {
        assert_eq!(wait(self.notices.recv()).await, Some(expected));
    }

    async fn stop(mut self, venue: &mut LocalVenue) -> (BinancePapiStream, Probe) {
        self.stop.cancel();
        self.expect(Notice::Gap(BinancePapiStreamGap::Stopped))
            .await;
        let (session, probe, result) = self.finish(venue).await;
        result.unwrap();
        (session, probe)
    }

    async fn finish(
        self,
        venue: &mut LocalVenue,
    ) -> (BinancePapiStream, Probe, anyhow::Result<()>) {
        venue
            .request(Method::DELETE, "/papi/v1/listenKey")
            .await
            .reply(StatusCode::OK, None);
        wait(self.task).await.unwrap()
    }
}

async fn wait<F: Future>(future: F) -> F::Output {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("scripted operation timed out")
}

fn fixture(name: &str) -> Frame {
    Frame::Text(fixture_value(name).to_string().into())
}

fn fixture_value(name: &str) -> Value {
    let events: Value = serde_json::from_str(FIXTURES).unwrap();
    events[name].clone()
}

async fn flush_events(socket: &mut WebSocketStream<TcpStream>) {
    let ping = b"confirm-frames".as_slice();
    wait(socket.send(Frame::Ping(ping.into()))).await.unwrap();
    loop {
        match wait(socket.next()).await.unwrap().unwrap() {
            Frame::Ping(_) => wait(socket.flush()).await.unwrap(),
            Frame::Pong(data) => {
                assert_eq!(data.as_ref(), ping);
                return;
            }
            frame => panic!("Expected a pong, received {frame:?}"),
        }
    }
}

async fn expect_closed(socket: &mut WebSocketStream<TcpStream>) {
    loop {
        match wait(socket.next()).await {
            Some(Ok(Frame::Ping(_))) => {}
            Some(Ok(Frame::Close(_))) | None => return,
            frame => panic!("Expected the socket to close, received {frame:?}"),
        }
    }
}

async fn advance_clock(duration: Duration) {
    tokio::time::pause();
    tokio::time::advance(duration).await;
    tokio::time::resume();
}

async fn advance_clock_while_alive(socket: &mut WebSocketStream<TcpStream>, mut time: Duration) {
    while !time.is_zero() {
        let elapsed = time.min(Duration::from_secs(2 * BINANCE_WS_HEARTBEAT_SECS));
        advance_clock(elapsed).await;
        flush_events(socket).await;
        time -= elapsed;
    }
}

#[tokio::test]
async fn test_bootstrap_preserves_updates_across_disconnect_and_suppresses_replays() {
    let (mut venue, session, probe) = LocalVenue::start().await;
    let mut stream = RunningStream::start(session, probe);
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Starting))
        .await;
    let mut initial = venue.accept("local-shared-key").await;
    let unresolved = venue.request(Method::GET, "/papi/v1/balance").await;

    initial.send(fixture("margin_order")).await.unwrap();
    initial.send(fixture("margin_order")).await.unwrap();
    flush_events(&mut initial).await;
    assert!(stream.notices.try_recv().is_err());
    initial.close(None).await.unwrap();
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Transport))
        .await;
    drop(unresolved);

    let mut replacement = venue.accept("local-shared-key").await;
    let balances = venue.request(Method::GET, "/papi/v1/balance").await;
    replacement.send(fixture("margin_order")).await.unwrap();
    replacement.send(fixture("margin_account")).await.unwrap();
    replacement.send(fixture("margin_account")).await.unwrap();
    replacement.send(fixture("balance")).await.unwrap();
    let mut account = fixture_value("account_um");
    account["a"]["B"][0]["bc"] = json!("3.125");
    let mut other_balance = account["a"]["B"][0].clone();
    other_balance["a"] = json!("ETH");
    other_balance["bc"] = json!("0");
    account["a"]["B"]
        .as_array_mut()
        .unwrap()
        .push(other_balance);

    let mut other_position = account["a"]["P"][0].clone();
    other_position["s"] = json!("AVAXUSDC");
    account["a"]["P"]
        .as_array_mut()
        .unwrap()
        .push(other_position);

    let account_frame = Frame::Text(account.to_string().into());
    account["a"]["B"][0]["bc"] = json!("3.1250");
    account["a"]["B"].as_array_mut().unwrap().reverse();
    account["a"]["P"].as_array_mut().unwrap().reverse();
    let _ = account.as_object_mut().unwrap().remove("i");
    let account_replay = Frame::Text(serde_json::to_string_pretty(&account).unwrap().into());
    account["fs"] = json!("CM");
    let coin_account = Frame::Text(account.to_string().into());

    let mut order = fixture_value("order_um");
    order["o"]["x"] = json!("CALCULATED");
    order["o"]["t"] = json!(901);
    let liquidation_frame = Frame::Text(order.to_string().into());
    replacement.send(account_frame).await.unwrap();
    replacement.send(account_replay.clone()).await.unwrap();
    replacement.send(coin_account).await.unwrap();
    replacement.send(liquidation_frame.clone()).await.unwrap();
    flush_events(&mut replacement).await;
    assert!(stream.notices.try_recv().is_err());

    balances.reply(
        StatusCode::OK,
        Some(json!([
            {"asset": "USDC", "crossMarginFree": "110.25"},
            {"asset": "BNB", "crossMarginFree": "3.55"}
        ])),
    );
    let rest_trade = json!([{"symbol": "ETHUSDC", "orderId": 531, "id": 901, "qty": "1.001"}]);
    venue.reply_trades(rest_trade).await;
    stream
        .expect(Notice::Ready(vec![
            (1, 1_800_000_000_009),
            (2, 1_800_000_000_011),
            (2, 1_800_000_000_008),
            (2, 1_800_000_000_001),
            (2, 1_800_000_000_001),
            (2, 1_800_000_000_003),
        ]))
        .await;

    replacement.send(fixture("margin_order")).await.unwrap();
    replacement.send(fixture("margin_account")).await.unwrap();
    replacement.send(account_replay).await.unwrap();
    replacement.send(liquidation_frame).await.unwrap();
    replacement
        .send(fixture("margin_self_match"))
        .await
        .unwrap();
    flush_events(&mut replacement).await;
    stream
        .expect(Notice::Applied(
            2,
            1_800_000_000_019,
            BinancePapiEventRoute::Execution(BinanceProductType::Margin),
        ))
        .await;
    assert!(stream.notices.try_recv().is_err());

    let (_, probe) = stream.stop(&mut venue).await;
    let symbol = Ustr::from("ETHUSDC");

    let margin_fill = BinancePapiTradeKey {
        product: BinanceProductType::Margin,
        symbol,
        order_id: 531,
        id: 0,
    };

    let margin_self_match = BinancePapiTradeKey {
        order_id: 532,
        ..margin_fill
    };

    let futures_fill = BinancePapiTradeKey {
        product: BinanceProductType::UsdM,
        id: 901,
        ..margin_fill
    };

    assert_eq!(
        probe.fills,
        AHashSet::from_iter([margin_fill, margin_self_match, futures_fill])
    );
    assert_eq!(probe.applied_qty, Decimal::new(5301, 3));
    assert_eq!(probe.futures_balance_change, Decimal::new(625, 2));
    assert_eq!(
        probe.balances,
        BTreeMap::from([
            (Ustr::from("USDC"), Decimal::ZERO),
            (Ustr::from("ETH"), Decimal::new(423_051, 5)),
            (Ustr::from("BNB"), Decimal::new(355, 2)),
        ])
    );
}

#[tokio::test]
async fn test_renews_recreates_invalid_and_expired_keys_and_restarts() {
    let (mut venue, session, probe) = LocalVenue::start().await;
    let mut stream = RunningStream::start(session, probe);
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Starting))
        .await;
    let mut initial = venue.accept("local-initial-key").await;
    venue.reply_recovery().await;
    stream.expect(Notice::Ready(vec![])).await;

    venue.renew(&mut initial).await.reply(StatusCode::OK, None);
    initial.send(fixture("risk")).await.unwrap();
    stream
        .expect(Notice::Applied(
            1,
            1_800_000_000_015,
            BinancePapiEventRoute::AccountAndExecutions,
        ))
        .await;
    flush_events(&mut initial).await;

    venue.renew(&mut initial).await.reply(
        StatusCode::BAD_REQUEST,
        Some(json!({"code":-1125,"msg":"This listenKey does not exist."})),
    );
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::ListenKeyExpired))
        .await;
    expect_closed(&mut initial).await;

    let mut second = venue.accept("local-second-key").await;
    venue.reply_recovery().await;
    stream.expect(Notice::Ready(vec![])).await;
    second.send(fixture("expired")).await.unwrap();
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::ListenKeyExpired))
        .await;
    expect_closed(&mut second).await;

    let mut third = venue.accept("local-third-key").await;
    venue.reply_recovery().await;
    stream.expect(Notice::Ready(vec![])).await;
    let (session, probe) = stream.stop(&mut venue).await;
    expect_closed(&mut third).await;

    let mut restart = RunningStream::start(session, probe);
    restart
        .expect(Notice::Gap(BinancePapiStreamGap::Starting))
        .await;
    let mut restarted = venue.accept("local-restart-key").await;
    venue.reply_recovery().await;
    restart.expect(Notice::Ready(vec![])).await;
    restarted.send(fixture("balance")).await.unwrap();
    restart
        .expect(Notice::Applied(
            4,
            1_800_000_000_008,
            BinancePapiEventRoute::Account,
        ))
        .await;
    let _ = restart.stop(&mut venue).await;
}

#[tokio::test]
async fn test_replaces_socket_before_twenty_four_hours() {
    let (mut venue, session, probe) = LocalVenue::start().await;
    let mut stream = RunningStream::start(session, probe);
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Starting))
        .await;
    let mut initial = venue.accept("local-rollover-key").await;
    venue.reply_recovery().await;
    stream.expect(Notice::Ready(vec![])).await;

    let renewals = 31;
    for _ in 0..renewals {
        venue.renew(&mut initial).await.reply(StatusCode::OK, None);
    }

    let elapsed = renewals * (RENEW_INTERVAL + Duration::from_secs(1));
    let remaining = ROLLOVER_INTERVAL
        .checked_sub(elapsed + Duration::from_secs(60))
        .unwrap();
    advance_clock_while_alive(&mut initial, remaining).await;
    assert!(stream.notices.try_recv().is_err());

    advance_clock(Duration::from_secs(2 * 60)).await;
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Rollover))
        .await;
    expect_closed(&mut initial).await;

    let _replacement = venue.accept("local-rollover-key").await;
    venue.reply_recovery().await;
    stream.expect(Notice::Ready(vec![])).await;
    let _ = stream.stop(&mut venue).await;
}

#[tokio::test]
async fn test_socket_silence_closes_readiness_and_requires_recovery() {
    let (mut venue, session, probe) = LocalVenue::start().await;
    let mut stream = RunningStream::start(session, probe);
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Starting))
        .await;
    let mut initial = venue.accept("local-silent-peer").await;
    venue.reply_recovery().await;
    stream.expect(Notice::Ready(vec![])).await;

    advance_clock(Duration::from_secs(BINANCE_WS_HEARTBEAT_SECS + 1)).await;
    assert_eq!(
        wait(initial.next()).await.unwrap().unwrap(),
        Frame::Ping(Vec::new().into())
    );
    advance_clock(HEARTBEAT_TIMEOUT).await;

    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Transport))
        .await;
    expect_closed(&mut initial).await;

    let mut replacement = venue.accept("local-recovered-peer").await;
    let balances = venue.request(Method::GET, "/papi/v1/balance").await;
    replacement.send(fixture("margin_account")).await.unwrap();
    flush_events(&mut replacement).await;
    assert!(stream.notices.try_recv().is_err());

    balances.reply(StatusCode::OK, Some(json!([])));
    venue.reply_trades(json!([])).await;
    stream
        .expect(Notice::Ready(vec![(2, 1_800_000_000_011)]))
        .await;
    let _ = stream.stop(&mut venue).await;
}

#[rstest::rstest]
#[case(Duration::ZERO, [500, 1_000])]
#[case(HEARTBEAT_TIMEOUT + Duration::from_secs(1), [0, 500])]
#[tokio::test]
async fn test_live_reconnect_resets_backoff_only_after_a_liveness_window(
    #[case] first_live_uptime: Duration,
    #[case] expected_delays_ms: [u128; 2],
) {
    let (mut venue, mut session, probe) = LocalVenue::start().await;
    let (notices, mut observed) = mpsc::unbounded_channel();
    let run = tokio::spawn(async move {
        let mut observer = Observer { probe, notices };
        let stop = CancellationToken::new();
        let mut backoff = ExponentialBackoff::new(
            Duration::from_millis(500),
            Duration::from_secs(30),
            2.0,
            0,
            true,
        )
        .unwrap();
        assert_eq!(backoff.next_duration(), Duration::ZERO);

        let mut delays = [0; 2];
        for delay in &mut delays {
            assert_eq!(
                session
                    .run_connection(&mut observer, &stop, &mut backoff)
                    .await
                    .unwrap(),
                BinancePapiStreamGap::Transport
            );
            *delay = backoff.next_duration().as_millis();
        }

        delays
    });

    for uptime in [first_live_uptime, Duration::ZERO] {
        let mut peer = venue.accept("local-backoff-key").await;
        venue.reply_recovery().await;
        assert_eq!(wait(observed.recv()).await, Some(Notice::Ready(vec![])));
        advance_clock_while_alive(&mut peer, uptime).await;
        peer.close(None).await.unwrap();
        assert_eq!(
            wait(observed.recv()).await,
            Some(Notice::Gap(BinancePapiStreamGap::Transport))
        );
    }

    assert_eq!(wait(run).await.unwrap(), expected_delays_ms);
}

#[tokio::test]
async fn test_invalid_socket_url_returns_a_configuration_error_and_closes_the_key() {
    let (mut venue, session, probe) = LocalVenue::start().await;
    let address = venue.ws_listener.local_addr().unwrap();
    let session = BinancePapiStream::new(session.http, Some(format!("https://{address}/pm")), None);
    let mut stream = RunningStream::start(session, probe);
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Starting))
        .await;
    venue
        .request(Method::POST, "/papi/v1/listenKey")
        .await
        .reply(
            StatusCode::OK,
            Some(json!({"listenKey": "local-invalid-url"})),
        );

    let (_, _, result) = stream.finish(&mut venue).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Invalid PAPI WebSocket configuration"
    );
    assert!(venue.requests.try_recv().is_err());
}

#[tokio::test]
async fn test_proxy_authentication_failure_closes_the_key_without_retrying() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (mut venue, session, probe) = LocalVenue::start().await;
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!(
        "http://local-user:local-password@{}",
        proxy.local_addr().unwrap()
    );
    let session = BinancePapiStream::new(session.http, Some(session.ws_url), Some(proxy_url));
    let mut stream = RunningStream::start(session, probe);
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Starting))
        .await;
    venue
        .request(Method::POST, "/papi/v1/listenKey")
        .await
        .reply(
            StatusCode::OK,
            Some(json!({"listenKey": "local-proxy-key"})),
        );

    let (connection, _) = wait(proxy.accept()).await.unwrap();
    let mut proxy_stream = BufReader::new(connection);
    let mut request = String::new();
    wait(proxy_stream.read_line(&mut request)).await.unwrap();
    let address = venue.ws_listener.local_addr().unwrap();
    assert_eq!(request.trim_end(), format!("CONNECT {address} HTTP/1.1"));

    loop {
        let mut header = String::new();
        assert_ne!(wait(proxy_stream.read_line(&mut header)).await.unwrap(), 0);

        if header == "\r\n" {
            break;
        }
    }

    wait(
        proxy_stream
            .get_mut()
            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n"),
    )
    .await
    .unwrap();

    let (_, _, result) = stream.finish(&mut venue).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "PAPI WebSocket proxy authentication was rejected"
    );
    assert!(venue.requests.try_recv().is_err());
}

#[derive(Default)]
struct RecoveryOrder {
    applied: Vec<u64>,
    cancel_during_recovery: Option<CancellationToken>,
    reject_recovery: bool,
}

impl BinancePapiStreamConsumer for RecoveryOrder {
    type Recovery = ();

    fn invalidate(&mut self, _: BinancePapiStreamGap) {}

    async fn recover(&mut self) -> anyhow::Result<Self::Recovery> {
        if let Some(stop) = &self.cancel_during_recovery {
            stop.cancel();
        }

        Ok(())
    }

    fn reconcile(
        &mut self,
        (): Self::Recovery,
        buffered: &[BinancePapiStreamUpdate],
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!self.reject_recovery, "Scripted reconciliation rejection");
        self.applied
            .extend(buffered.iter().map(|update| update.event.event_time()));
        Ok(())
    }

    fn apply(&mut self, update: &BinancePapiStreamUpdate) -> anyhow::Result<()> {
        self.applied.push(update.event.event_time());
        Ok(())
    }
}

async fn socket_with_frames(
    session: &BinancePapiStream,
    frames: impl IntoIterator<Item = Frame>,
    cancel_on_receive: Option<CancellationToken>,
) -> (PapiSocket<'_>, WebSocketStream<tokio::io::DuplexStream>) {
    use nautilus_network::transport::{BoxedWsTransport, tungstenite::TungsteniteTransport};
    use tokio::io::duplex;
    use tokio_tungstenite::tungstenite::protocol::Role;

    let (server, client) = duplex(32_768);
    let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    for frame in frames {
        server.send(frame).await.unwrap();
    }

    let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;

    let transport: BoxedWsTransport =
        Box::pin(TungsteniteTransport::new(client).map(move |frame| {
            if let Some(stop) = &cancel_on_receive {
                stop.cancel();
            }

            frame
        }));

    let (_, reader) = transport.split();

    let socket = PapiSocket {
        reader,
        generation: 1,
        receive_by: Instant::now() + HEARTBEAT_TIMEOUT,
        roll_at: Box::pin(sleep(ROLLOVER_INTERVAL)),
        renewal: renewal_at(&session.http, Instant::now() + RENEW_INTERVAL),
        http: &session.http,
    };

    (socket, server)
}

#[tokio::test]
async fn test_ready_recovery_drains_available_updates_in_order() {
    let (_venue, session, _) = LocalVenue::start().await;
    let (mut socket, mut peer) = socket_with_frames(
        &session,
        [
            fixture("balance"),
            fixture("margin_account"),
            fixture("risk"),
        ],
        None,
    )
    .await;
    let stop = CancellationToken::new();
    let mut received = ReceivedEvents::default();
    let mut consumer = RecoveryOrder::default();
    received
        .buffer(wait(socket.next(&stop)).await.unwrap())
        .unwrap();
    wait(received.recover(&mut consumer, &mut socket, &stop))
        .await
        .unwrap();

    assert_eq!(
        consumer.applied,
        vec![1_800_000_000_008, 1_800_000_000_011, 1_800_000_000_015]
    );
    peer.send(fixture("order_um")).await.unwrap();
    received
        .apply(&mut consumer, wait(socket.next(&stop)).await.unwrap())
        .unwrap();
    assert_eq!(
        consumer.applied,
        vec![
            1_800_000_000_008,
            1_800_000_000_011,
            1_800_000_000_015,
            1_800_000_000_003
        ]
    );
}

#[tokio::test]
async fn test_ready_recovery_limits_the_number_of_queued_frames_it_reads() {
    let (_venue, session, _) = LocalVenue::start().await;
    let frames = std::iter::repeat_n(Frame::Pong(Vec::new().into()), RECOVERY_EVENTS_CAPACITY)
        .chain([fixture("balance")]);
    let (mut socket, _peer) = socket_with_frames(&session, frames, None).await;
    let stop = CancellationToken::new();
    let mut received = ReceivedEvents::default();
    let mut consumer = RecoveryOrder::default();
    wait(received.recover(&mut consumer, &mut socket, &stop))
        .await
        .unwrap();

    assert_eq!(consumer.applied, Vec::<u64>::new());
    let unread = wait(socket.next(&stop)).await.unwrap();
    assert_eq!(unread.event.event_time(), 1_800_000_000_008);
}

#[tokio::test]
async fn test_order_replay_does_not_merge_distinct_updates_with_unreliable_ids() {
    let (_venue, session, _) = LocalVenue::start().await;
    let mut margin = fixture_value("margin_order");
    margin["x"] = json!("NEW");
    margin["X"] = json!("NEW");
    margin["t"] = json!(-1);
    margin["I"] = json!(0);
    for field in ["l", "z", "L", "n", "Y", "Z"] {
        margin[field] = json!("0");
    }

    margin["N"] = Value::Null;
    let margin_new = Frame::Text(margin.to_string().into());
    margin["x"] = json!("CANCELED");
    margin["X"] = json!("CANCELED");
    margin["w"] = json!(false);
    margin["E"] = json!(1_800_000_000_021_u64);
    let margin_cancelled = Frame::Text(margin.to_string().into());

    let mut futures = fixture_value("order_um");
    futures["o"]["x"] = json!("CALCULATED");
    let first_fill = Frame::Text(futures.to_string().into());
    futures["o"]["X"] = json!("FILLED");
    futures["o"]["l"] = json!("1.014");
    futures["o"]["z"] = json!("2.015");
    futures["E"] = json!(1_800_000_000_022_u64);
    let second_fill = Frame::Text(futures.to_string().into());

    let (mut socket, _peer) = socket_with_frames(
        &session,
        [
            margin_new.clone(),
            margin_new,
            margin_cancelled,
            first_fill.clone(),
            first_fill,
            second_fill,
        ],
        None,
    )
    .await;
    let stop = CancellationToken::new();
    let mut received = ReceivedEvents::default();
    let mut consumer = RecoveryOrder::default();
    wait(received.recover(&mut consumer, &mut socket, &stop))
        .await
        .unwrap();

    assert_eq!(
        consumer.applied,
        vec![
            1_800_000_000_009,
            1_800_000_000_021,
            1_800_000_000_003,
            1_800_000_000_022
        ]
    );
}

#[rstest::rstest]
#[case(Frame::Close(None), BinancePapiStreamGap::Transport)]
#[case(fixture("expired"), BinancePapiStreamGap::ListenKeyExpired)]
#[case(Frame::Text("{".into()), BinancePapiStreamGap::InvalidEvent)]
#[case(Frame::Binary(vec![1].into()), BinancePapiStreamGap::InvalidEvent)]
#[tokio::test]
async fn test_recovery_does_not_reconcile_after_an_observed_gap(
    #[case] gap_frame: Frame,
    #[case] gap: BinancePapiStreamGap,
) {
    let (_venue, session, _) = LocalVenue::start().await;
    let (mut socket, _peer) = socket_with_frames(
        &session,
        [
            fixture("balance"),
            fixture("balance"),
            fixture("margin_account"),
            gap_frame,
        ],
        None,
    )
    .await;
    let stop = CancellationToken::new();
    let mut received = ReceivedEvents::default();
    let mut consumer = RecoveryOrder::default();
    received
        .buffer(wait(socket.next(&stop)).await.unwrap())
        .unwrap();
    let result = wait(received.recover(&mut consumer, &mut socket, &stop)).await;

    assert_eq!(result, Err(gap));
    assert_eq!(consumer.applied, Vec::<u64>::new());
    assert_eq!(
        received
            .buffered
            .iter()
            .map(|update| update.event.event_time())
            .collect::<Vec<_>>(),
        vec![1_800_000_000_008, 1_800_000_000_011]
    );
}

#[tokio::test]
async fn test_stop_during_ready_recovery_keeps_admission_closed() {
    let (_venue, session, _) = LocalVenue::start().await;
    let (mut socket, _peer) = socket_with_frames(&session, [fixture("balance")], None).await;
    let stop = CancellationToken::new();
    let mut received = ReceivedEvents::default();

    let mut consumer = RecoveryOrder {
        cancel_during_recovery: Some(stop.clone()),
        ..RecoveryOrder::default()
    };

    let result = wait(received.recover(&mut consumer, &mut socket, &stop)).await;

    assert_eq!(result, Err(BinancePapiStreamGap::Stopped));
    assert_eq!(consumer.applied, Vec::<u64>::new());
}

#[tokio::test]
async fn test_stop_during_handoff_preserves_the_received_update() {
    let (_venue, session, _) = LocalVenue::start().await;
    let stop = CancellationToken::new();
    let (mut socket, _peer) =
        socket_with_frames(&session, [fixture("balance")], Some(stop.clone())).await;
    let mut received = ReceivedEvents::default();
    let mut consumer = RecoveryOrder::default();
    let result = wait(received.recover(&mut consumer, &mut socket, &stop)).await;

    assert_eq!(result, Err(BinancePapiStreamGap::Stopped));
    assert_eq!(consumer.applied, Vec::<u64>::new());
    assert_eq!(received.buffered.len(), 1);
    assert_eq!(received.buffered[0].event.event_time(), 1_800_000_000_008);
}

#[rstest::rstest]
#[case(false, Ok(()), RECOVERY_EVENTS_CAPACITY, 0)]
#[case(
    true,
    Err(BinancePapiStreamGap::RecoveryBufferFull),
    0,
    RECOVERY_EVENTS_CAPACITY
)]
#[tokio::test]
async fn test_ready_recovery_can_finish_at_capacity(
    #[case] reject_recovery: bool,
    #[case] expected: Result<(), BinancePapiStreamGap>,
    #[case] applied_count: usize,
    #[case] pending_count: usize,
) {
    use crate::papi::websocket::messages::BinancePapiMarginBalance;

    let (_venue, session, _) = LocalVenue::start().await;
    let (mut socket, _peer) = socket_with_frames(&session, [fixture("margin_account")], None).await;
    let mut received = ReceivedEvents::default();

    for index in 1..RECOVERY_EVENTS_CAPACITY as u64 {
        let event = BinancePapiEvent::MarginBalance(BinancePapiMarginBalance {
            event_time: index,
            asset: Ustr::from("BTC"),
            delta: Decimal::ONE,
            update_id: index,
            clear_time: index,
        });

        let key = ReplayKey::from_event(&event, "");
        received
            .buffer(BinancePapiStreamUpdate {
                generation: 1,
                received_at: Instant::now(),
                event,
                key,
            })
            .unwrap();
    }

    let stop = CancellationToken::new();

    let mut consumer = RecoveryOrder {
        reject_recovery,
        ..RecoveryOrder::default()
    };

    let result = wait(received.recover(&mut consumer, &mut socket, &stop)).await;

    let final_time = consumer.applied.last().copied().or_else(|| {
        received
            .buffered
            .last()
            .map(|update| update.event.event_time())
    });

    assert_eq!(result, expected);
    assert_eq!(consumer.applied.len(), applied_count);
    assert_eq!(received.buffered.len(), pending_count);
    assert_eq!(final_time, Some(1_800_000_000_011));
}

#[tokio::test]
async fn test_full_recovery_buffer_returns_every_received_update_with_readiness_closed() {
    async fn send_updates(
        socket: &mut WebSocketStream<TcpStream>,
        indices: std::ops::Range<usize>,
    ) {
        let mut update = fixture_value("balance");
        for index in indices {
            update["E"] = json!(1_800_000_000_000 + index);
            update["U"] = json!(index);
            wait(socket.send(Frame::Text(update.to_string().into())))
                .await
                .unwrap();
        }
    }

    let (mut venue, session, probe) = LocalVenue::start().await;
    let mut stream = RunningStream::start(session, probe);
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Starting))
        .await;
    let mut initial = venue.accept("local-buffer-first-key").await;
    let balances = venue.request(Method::GET, "/papi/v1/balance").await;
    let midpoint = RECOVERY_EVENTS_CAPACITY / 2;
    send_updates(&mut initial, 0..midpoint).await;
    flush_events(&mut initial).await;
    initial.close(None).await.unwrap();
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Transport))
        .await;
    drop(balances);

    let mut replacement = venue.accept("local-buffer-second-key").await;
    let balances = venue.request(Method::GET, "/papi/v1/balance").await;
    send_updates(&mut replacement, midpoint..RECOVERY_EVENTS_CAPACITY).await;
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::RecoveryBufferFull))
        .await;
    expect_closed(&mut replacement).await;
    drop(balances);

    let (_, probe, result) = stream.finish(&mut venue).await;
    let error = result
        .unwrap_err()
        .downcast::<BinancePapiRecoveryBufferFull>()
        .unwrap();
    let observed: Vec<_> = error
        .updates
        .iter()
        .map(|update| (update.generation, update.event.event_time()))
        .collect();

    let expected: Vec<_> = (0..RECOVERY_EVENTS_CAPACITY)
        .map(|index| {
            let generation = if index < midpoint { 1 } else { 2 };
            (generation, 1_800_000_000_000 + index as u64)
        })
        .collect();

    assert_eq!(observed, expected);
    assert_eq!(error.to_string(), "PAPI recovery buffer reached capacity");
    assert_eq!(
        format!("{error:?}"),
        format!("BinancePapiRecoveryBufferFull {{ updates_len: {RECOVERY_EVENTS_CAPACITY} }}")
    );
    assert_eq!(probe.balances, BTreeMap::new());
    assert!(venue.requests.try_recv().is_err());
}

#[tokio::test]
async fn test_rejected_update_is_retried_through_recovery_once() {
    let (mut venue, session, mut probe) = LocalVenue::start().await;
    probe.reject_event_time = Some(1_800_000_000_009);
    let mut stream = RunningStream::start(session, probe);
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Starting))
        .await;
    let mut initial = venue.accept("local-rejected-key").await;
    venue.reply_recovery().await;
    stream.expect(Notice::Ready(vec![])).await;

    initial.send(fixture("margin_order")).await.unwrap();
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::ApplyFailed))
        .await;

    let mut replacement = venue.accept("local-rejected-key").await;
    venue.reply_recovery().await;
    stream
        .expect(Notice::Ready(vec![(1, 1_800_000_000_009)]))
        .await;

    replacement.send(fixture("margin_order")).await.unwrap();
    replacement.send(fixture("balance")).await.unwrap();
    stream
        .expect(Notice::Applied(
            2,
            1_800_000_000_008,
            BinancePapiEventRoute::Account,
        ))
        .await;

    let (_, probe) = stream.stop(&mut venue).await;

    let trade = BinancePapiTradeKey {
        product: BinanceProductType::Margin,
        symbol: Ustr::from("ETHUSDC"),
        order_id: 531,
        id: 0,
    };

    assert_eq!(probe.fills, AHashSet::from_iter([trade]));
    assert_eq!(probe.applied_qty, Decimal::new(215, 2));
}

#[rstest::rstest]
#[case(Some(StatusCode::OK))]
#[case(Some(StatusCode::UNAUTHORIZED))]
#[case(None)]
#[tokio::test]
async fn test_shutdown_during_creation_closes_the_key_before_any_socket_opens(
    #[case] create_status: Option<StatusCode>,
) {
    let (mut venue, session, probe) = LocalVenue::start().await;
    let mut stream = RunningStream::start(session, probe);
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Starting))
        .await;
    let create = venue.request(Method::POST, "/papi/v1/listenKey").await;

    stream.stop.cancel();

    let stalled = if let Some(status) = create_status {
        let response = if status.is_success() {
            json!({"listenKey": "local-shutdown-key"})
        } else {
            json!({"code": -2015, "msg": "Invalid API-key, IP, or permissions for action"})
        };

        create.reply(status, Some(response));
        None
    } else {
        advance_clock(LISTEN_KEY_TIMEOUT + Duration::from_secs(1)).await;
        Some(create)
    };

    let _ = stream.stop(&mut venue).await;
    drop(stalled);

    assert!(venue.ws_listener.accept().now_or_never().is_none());
    assert!(venue.requests.try_recv().is_err());
}

#[tokio::test]
async fn test_incomplete_rest_recovery_keeps_admission_closed_and_replays_pending_events() {
    let (mut venue, session, probe) = LocalVenue::start().await;
    let mut stream = RunningStream::start(session, probe);
    stream
        .expect(Notice::Gap(BinancePapiStreamGap::Starting))
        .await;
    let mut initial = venue.accept("local-incomplete-recovery").await;
    let balances = venue.request(Method::GET, "/papi/v1/balance").await;

    initial.send(fixture("margin_account")).await.unwrap();
    flush_events(&mut initial).await;
    balances.reply(
        StatusCode::OK,
        Some(json!({"asset": "USDC", "crossMarginFree": "110.25"})),
    );

    stream
        .expect(Notice::Gap(BinancePapiStreamGap::RecoveryFailed))
        .await;
    let _replacement = venue.accept("local-incomplete-recovery").await;
    venue.reply_recovery().await;
    stream
        .expect(Notice::Ready(vec![(1, 1_800_000_000_011)]))
        .await;

    let (_, probe) = stream.stop(&mut venue).await;
    assert_eq!(
        probe.balances,
        BTreeMap::from([
            (Ustr::from("USDC"), Decimal::ZERO),
            (Ustr::from("ETH"), Decimal::new(423_051, 5)),
        ])
    );
}
