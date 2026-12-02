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

use std::{cell::RefCell, rc::Rc, time::Duration};

use nautilus_aperiodic::{config::AperiodicDataClientConfig, data::AperiodicDataClient};
use nautilus_common::{
    cache::Cache,
    clients::DataClient,
    clock::{Clock, VirtualClock},
    live::dst::{task, time},
    messages::{
        DataEvent,
        data::{
            DataResponse, DataResponseEnvelope, RequestCommand, RequestInstrument,
            RequestInstruments,
        },
    },
    msgbus::{self, TypedHandler},
};
use nautilus_core::{
    Params, UUID4, UnixNanos, string::secret::SecretString, time::get_atomic_clock_realtime,
};
use nautilus_data::{client::DataClientAdapter, engine::DataEngine};
use nautilus_model::{
    data::Data,
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
    types::Currency,
};
use nautilus_network::dst::net::{TcpListener, TcpStream};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const INSTRUMENT_ID: &str = "BTCUSDT-PERP.BINANCE";
const EXCHANGE_INFO: &str = include_str!("../../test_data/binance_usdm_exchange_info.json");
const TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_instrument_requests_fetch_fresh_definitions() {
    let (listener, url) = definition_peer().await;
    let peer = task::spawn(serve_definitions(listener));
    let (mut client, mut receiver) = definition_client(url);

    let id = InstrumentId::from(INSTRUMENT_ID);
    let client_id = client.client_id();
    let params = Params::new([("test".to_string(), json!("definition"))].into());
    let start = get_atomic_clock_realtime().get_time_ns();
    let end = UnixNanos::from(u64::from(start) + 60_000_000_000);
    let single_id = UUID4::new();
    let list_id = UUID4::new();
    let missing_id = UUID4::new();

    time::timeout(TEST_TIMEOUT, client.connect())
        .await
        .unwrap()
        .unwrap();

    let DataEvent::Data(Data::Instrument(startup)) = next_event(&mut receiver).await else {
        panic!("expected startup instrument");
    };

    assert_definition(&startup, "0.10");

    client
        .request_instrument(RequestInstrument::new(
            id,
            Some(start.to_datetime_utc()),
            Some(end.to_datetime_utc()),
            Some(client_id),
            single_id,
            UnixNanos::default(),
            Some(params.clone()),
        ))
        .unwrap();

    let DataEvent::Response(DataResponse::Instrument(single)) = next_event(&mut receiver).await
    else {
        panic!("expected instrument response");
    };

    assert_eq!(single.correlation_id, single_id);
    assert_eq!(single.client_id, client_id);
    assert_eq!(single.instrument_id, id);
    assert_eq!(single.start, Some(start));
    assert_eq!(single.end, Some(end));
    assert_eq!(single.params, Some(params.clone()));
    assert_definition(&single.data, "0.20");
    assert_current_definition(&client, &mut receiver, &startup).await;

    client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            Some(client_id),
            Some(Venue::from("BINANCE")),
            list_id,
            UnixNanos::default(),
            Some(params.clone()),
        ))
        .unwrap();

    let DataEvent::Data(Data::Instrument(updated)) = next_event(&mut receiver).await else {
        panic!("expected definition publication before the list response");
    };

    assert_definition(&updated, "0.50");

    let DataEvent::Response(DataResponse::Instruments(list)) = next_event(&mut receiver).await
    else {
        panic!("expected instruments response");
    };

    assert_eq!(list.correlation_id, list_id);
    assert_eq!(list.client_id, client_id);
    assert_eq!(list.venue, Venue::from("BINANCE"));
    assert_eq!(list.start, None);
    assert_eq!(list.end, None);
    assert_eq!(list.params, Some(params));

    let [instrument] = list.data.as_slice() else {
        panic!("expected exactly one instrument");
    };

    assert_definition(instrument, "0.50");
    assert!(instrument.same_definition(&updated));

    let malformed_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            id,
            None,
            None,
            Some(client_id),
            malformed_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let DataEvent::RequestFailed(failure) = next_event(&mut receiver).await else {
        panic!("expected a request failure for the malformed bound");
    };

    assert_eq!(failure.request_id, malformed_id);
    assert_eq!(
        failure.reason,
        "Missing or invalid Binance USD-M quantity bounds for BTCUSDT",
    );
    assert!(failure.response.is_none());
    assert_current_definition(&client, &mut receiver, &updated).await;

    client
        .request_instrument(RequestInstrument::new(
            id,
            None,
            None,
            Some(client_id),
            missing_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let DataEvent::RequestFailed(failure) = next_event(&mut receiver).await else {
        panic!("expected a request failure after the instrument disappears");
    };

    assert_eq!(failure.request_id, missing_id);
    assert_eq!(
        failure.reason,
        "Binance USD-M exchangeInfo has no BTCUSDT definition"
    );
    assert!(failure.response.is_none());

    let received = time::timeout(TEST_TIMEOUT, peer).await.unwrap().unwrap();
    assert!(startup.ts_init() < received[0]);
    assert!(single.data.ts_init() < received[1]);
    assert!(instrument.ts_init() < received[3]);
    client.disconnect().await.unwrap();
    assert!(client.is_disconnected());
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_disconnect_completes_pending_definition_requests() {
    let (listener, url) = definition_peer().await;
    let peer = task::spawn(async move {
        write_definition(read_definition_request(&listener).await, EXCHANGE_INFO).await;
        let held = read_definition_request(&listener).await;
        (listener, held)
    });

    let (mut client, mut events) = definition_client(url);
    client.connect().await.unwrap();
    assert!(matches!(
        next_event(&mut events).await,
        DataEvent::Data(Data::Instrument(_))
    ));

    let held_id = UUID4::new();
    let next_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            InstrumentId::from(INSTRUMENT_ID),
            None,
            None,
            Some(client.client_id()),
            held_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    let (_listener, _held) = time::timeout(TEST_TIMEOUT, peer).await.unwrap().unwrap();
    client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            Some(client.client_id()),
            None,
            next_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    client.disconnect().await.unwrap();
    client.stop().unwrap();

    for id in [held_id, next_id] {
        let DataEvent::RequestFailed(failure) = next_event(&mut events).await else {
            panic!("expected terminal cancellation");
        };

        assert_eq!(failure.request_id, id);
        assert_eq!(failure.reason, "Aperiodic client disconnected");
        assert!(failure.response.is_none());
    }

    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::past("1970-01-01T00:00:01Z", false)]
#[case::pre_epoch("1969-12-31T23:59:59Z", true)]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_past_definition_windows_fail_both_engine_requests(
    #[case] end: &str,
    #[case] pre_epoch: bool,
) {
    let (listener, url) = definition_peer().await;

    let peer = task::spawn(async move {
        let fetches = if pre_epoch { 1 } else { 3 };
        for _ in 0..fetches {
            write_definition(read_definition_request(&listener).await, EXCHANGE_INFO).await;
        }
    });

    let (mut client, mut events) = definition_client(url);
    let client_id = client.client_id();
    client.connect().await.unwrap();

    let DataEvent::Data(startup) = next_event(&mut events).await else {
        panic!("expected startup definition");
    };

    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine = DataEngine::new(clock, Rc::clone(&cache), None);
    engine.process_data(startup);
    engine.register_client(
        DataClientAdapter::new(client_id, None, true, true, Box::new(client)),
        None,
    );
    let id = InstrumentId::from(INSTRUMENT_ID);
    let end = Some(end.parse().unwrap());
    let params = Params::new([("force_instrument_update".into(), json!(true))].into());

    for request in [
        RequestCommand::Instrument(RequestInstrument::new(
            id,
            None,
            end,
            Some(client_id),
            UUID4::new(),
            UnixNanos::default(),
            Some(params.clone()),
        )),
        RequestCommand::Instruments(RequestInstruments::new(
            None,
            end,
            Some(client_id),
            None,
            UUID4::new(),
            UnixNanos::default(),
            Some(params),
        )),
    ] {
        let request_id = *request.request_id();
        let replies = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&replies);
        msgbus::register_response_handler(
            &request_id,
            TypedHandler::from(move |response: &DataResponseEnvelope| {
                recorded.borrow_mut().push(response.clone());
            }),
        );

        let reason = if pre_epoch {
            let e = engine.execute_request(request).unwrap_err();
            assert_eq!(
                format!("{e:#}"),
                "Data client APERIODIC request failed: DateTime timestamp cannot be negative: -1000000000",
            );
            "Data client APERIODIC request failed"
        } else {
            engine.execute_request(request).unwrap();

            let DataEvent::RequestFailed(failure) = next_event(&mut events).await else {
                panic!("expected a failure for a past snapshot window");
            };

            engine.request_failed(failure);
            "Current Binance definition is outside the requested time range"
        };

        let replies = replies.borrow();

        let [reply] = replies.as_slice() else {
            panic!("expected one terminal callback");
        };

        assert_eq!(*reply.correlation_id(), request_id);
        assert!(reply.completed());
        assert_eq!(reply.failure_reason(), Some(reason));
        assert!(reply.response().is_none());
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    assert_definition(cache.borrow().instrument(&id).unwrap(), "0.10");
    time::timeout(TEST_TIMEOUT, peer).await.unwrap().unwrap();
    engine.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_binance_can_own_instrument_publication() {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let client_id = ClientId::from("APERIODIC");
    let mut client = AperiodicDataClient::new(
        client_id,
        AperiodicDataClientConfig::builder()
            .api_key(SecretString::from("test-api-key"))
            .base_url_http_binance("http://127.0.0.1:1".into())
            .publish_instrument(false)
            .build(),
        sender.into(),
    )
    .unwrap();

    client.connect().await.unwrap();
    assert!(client.is_connected());
    assert_eq!(client.client_id(), client_id);
    assert_eq!(client.venue(), None);
    assert!(!client.allows_implicit_default_routing());

    let request = RequestInstrument::new(
        InstrumentId::from(INSTRUMENT_ID),
        None,
        None,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let err = client.request_instrument(request).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Aperiodic instrument publication is disabled; request the instrument from Binance"
    );
    assert!(matches!(
        receiver.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::delivery("contractType", "CURRENT_QUARTER")]
#[case::tradfi("underlyingType", "EQUITY")]
#[case::wrong_pair("pair", "BTCUSDC")]
#[case::wrong_base("baseAsset", "ETH")]
#[case::wrong_quote("quoteAsset", "USDC")]
#[case::wrong_settlement("marginAsset", "BTC")]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_rejects_mismatched_binance_definitions(#[case] field: &str, #[case] value: &str) {
    let mut info: Value = serde_json::from_str(EXCHANGE_INFO).unwrap();
    info["symbols"][0][field] = json!(value);
    let err = connect_with_invalid_definition(info).await;

    assert_eq!(
        err.to_string(),
        "Unexpected Binance USD-M contract for BTCUSDT"
    );
}

#[rstest]
#[case("PRE_TRADING")]
#[case("FUTURE_STATUS")]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_rejects_inactive_binance_definition(#[case] status: &str) {
    let mut info: Value = serde_json::from_str(EXCHANGE_INFO).unwrap();
    info["symbols"][0]["status"] = json!(status);
    let err = connect_with_invalid_definition(info).await;

    assert_eq!(err.to_string(), "Binance USD-M BTCUSDT is not trading");
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_metadata_http_failure_does_not_publish_definition() {
    let (listener, url) = definition_peer().await;
    let peer = task::spawn(async move {
        let mut stream = read_definition_request(&listener).await;
        stream
            .write_all(
                b"HTTP/1.1 429 Too Many Requests\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
    });

    let (mut client, mut receiver) = definition_client(url);

    let err = time::timeout(TEST_TIMEOUT, client.connect())
        .await
        .unwrap()
        .unwrap_err();
    time::timeout(TEST_TIMEOUT, peer).await.unwrap().unwrap();

    assert_eq!(
        err.to_string(),
        "Binance USD-M exchangeInfo returned HTTP 429"
    );
    assert!(client.is_disconnected());
    assert!(matches!(
        receiver.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::rate_limit(429)]
#[case::ip_ban(418)]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_metadata_requests_respect_retry_after(#[case] status: u16) {
    let retry_after_secs = 60;
    let (listener, url) = definition_peer().await;
    let (allow_request, allowed) = tokio::sync::oneshot::channel();

    let peer = task::spawn(async move {
        write_definition(read_definition_request(&listener).await, EXCHANGE_INFO).await;
        let mut limited = read_definition_request(&listener).await;
        let reply = format!(
            "HTTP/1.1 {status} Rate limited\r\nretry-after: {retry_after_secs}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        limited.write_all(reply.as_bytes()).await.unwrap();
        limited.shutdown().await.unwrap();

        let next = read_definition_request(&listener).await;
        let mut allowed = allowed;
        allowed.try_recv().expect("metadata GET during cooldown");
        write_definition(next, EXCHANGE_INFO).await;
    });

    let (mut client, mut events) = definition_client(url);
    client.connect().await.unwrap();

    let DataEvent::Data(Data::Instrument(initial)) = next_event(&mut events).await else {
        panic!("expected startup definition");
    };

    let request = || {
        let request_id = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                InstrumentId::from(INSTRUMENT_ID),
                None,
                None,
                Some(client.client_id()),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        request_id
    };

    let limited_id = request();

    let DataEvent::RequestFailed(limited) = next_event(&mut events).await else {
        panic!("expected rate-limit failure");
    };

    assert_eq!(limited.request_id, limited_id);
    assert_eq!(
        limited.reason,
        format!("Binance USD-M exchangeInfo returned HTTP {status}")
    );
    assert!(limited.response.is_none());

    let blocked_id = request();

    let DataEvent::RequestFailed(blocked) = next_event(&mut events).await else {
        panic!("expected local cooldown failure");
    };

    assert_eq!(blocked.request_id, blocked_id);
    assert_eq!(
        blocked.reason,
        "Binance USD-M exchangeInfo is in a rate-limit cooldown"
    );
    assert!(blocked.response.is_none());

    client.disconnect().await.unwrap();

    let retry_after = Duration::from_secs(retry_after_secs);
    #[cfg(all(feature = "simulation", madsim))]
    time::sleep(retry_after).await;

    #[cfg(not(all(feature = "simulation", madsim)))]
    {
        tokio::time::pause();
        tokio::time::advance(retry_after).await;
        tokio::time::resume();
    }

    allow_request.send(()).unwrap();
    time::timeout(TEST_TIMEOUT, client.connect())
        .await
        .unwrap()
        .unwrap();

    let DataEvent::Data(Data::Instrument(reconnected)) = next_event(&mut events).await else {
        panic!("expected definition publication after cooldown");
    };

    assert!(reconnected.same_definition(&initial));
    time::timeout(TEST_TIMEOUT, peer).await.unwrap().unwrap();
    client.disconnect().await.unwrap();
}

#[rstest]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_rejects_invalid_native_size_increment() {
    let mut info: Value = serde_json::from_str(EXCHANGE_INFO).unwrap();
    info["symbols"][0]["filters"][1]["stepSize"] = json!("0");
    let err = connect_with_invalid_definition(info).await;

    assert_eq!(
        err.to_string(),
        "invalid `Quantity` for 'size_increment' not positive, was 0"
    );
}

#[rstest]
#[case::non_finite("NaN")]
#[case::out_of_range("79228162514264337593543950335")]
#[case::rounds_to_zero("0.000000001")]
#[case::rounds_to_nonzero("5.000000001")]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_rejects_invalid_native_minimum_notional(#[case] notional: &str) {
    let mut info: Value = serde_json::from_str(EXCHANGE_INFO).unwrap();
    info["symbols"][0]["filters"][2]["notional"] = json!(notional);
    let err = connect_with_invalid_definition(info).await;

    assert_eq!(
        err.to_string(),
        format!("Invalid Binance Futures minimum notional: {notional}"),
    );
}

async fn assert_current_definition(
    client: &AperiodicDataClient,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    expected: &InstrumentAny,
) {
    let request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            expected.id(),
            None,
            None,
            Some(client.client_id()),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let DataEvent::Response(DataResponse::Instrument(response)) = next_event(receiver).await else {
        panic!("expected the unchanged definition response without a publication");
    };

    assert_eq!(response.correlation_id, request_id);
    assert!(response.data.same_definition(expected));
}

async fn connect_with_invalid_definition(info: Value) -> anyhow::Error {
    let (listener, url) = definition_peer().await;
    let peer = task::spawn(async move {
        let stream = read_definition_request(&listener).await;
        write_definition(stream, &info.to_string()).await;
    });

    let (mut client, mut events) = definition_client(url);

    let err = time::timeout(TEST_TIMEOUT, client.connect())
        .await
        .unwrap()
        .unwrap_err();
    time::timeout(TEST_TIMEOUT, peer).await.unwrap().unwrap();

    assert!(client.is_disconnected());
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    err
}

async fn next_event(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> DataEvent {
    time::timeout(TEST_TIMEOUT, receiver.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn definition_peer() -> (TcpListener, String) {
    #[cfg(all(feature = "simulation", madsim))]
    let address = "127.0.0.1:18080";
    #[cfg(not(all(feature = "simulation", madsim)))]
    let address = "127.0.0.1:0";
    let listener = TcpListener::bind(address).await.unwrap();
    #[cfg(not(all(feature = "simulation", madsim)))]
    let address = listener.local_addr().unwrap();

    (listener, format!("http://{address}/"))
}

fn definition_client(
    url: String,
) -> (
    AperiodicDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let client = AperiodicDataClient::new(
        ClientId::from("APERIODIC"),
        AperiodicDataClientConfig::builder()
            .api_key(SecretString::from("test-api-key"))
            .base_url_http_binance(url)
            .build(),
        sender.into(),
    )
    .unwrap();

    (client, receiver)
}

async fn serve_definitions(listener: TcpListener) -> Vec<UnixNanos> {
    let mut received = Vec::new();

    for (tick, corrupt_bound) in [
        (Some("0.10"), false),
        (Some("0.20"), false),
        (Some("0.10"), false),
        (Some("0.50"), false),
        (Some("0.50"), true),
        (Some("0.50"), false),
        (None, false),
    ] {
        let stream = read_definition_request(&listener).await;
        received.push(get_atomic_clock_realtime().get_time_ns());

        let mut info: Value = serde_json::from_str(EXCHANGE_INFO).unwrap();
        if let Some(tick) = tick {
            info["symbols"][0]["filters"][0]["tickSize"] = json!(tick);
        } else {
            info["symbols"].as_array_mut().unwrap().remove(0);
        }

        if corrupt_bound {
            info["symbols"][0]["filters"][1]["maxQty"] = json!("invalid");
        }

        write_definition(stream, &info.to_string()).await;
    }

    received
}

async fn read_definition_request(listener: &TcpListener) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(stream.read_u8().await.unwrap());
    }

    let request = std::str::from_utf8(&request).unwrap();
    assert_eq!(
        request.lines().next(),
        Some("GET /fapi/v1/exchangeInfo HTTP/1.1")
    );
    let request = request.to_ascii_lowercase();
    assert!(!request.contains("x-mbx-apikey:"));
    assert!(!request.contains("authorization:"));
    assert!(!request.contains("test-api-key"));
    stream
}

async fn write_definition(mut stream: TcpStream, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
}

fn assert_definition(instrument: &InstrumentAny, tick: &str) {
    let InstrumentAny::CryptoPerpetual(instrument) = instrument else {
        panic!("expected a crypto perpetual");
    };

    let tick = Decimal::from_str_exact(tick).unwrap();
    assert_eq!(instrument.id, InstrumentId::from(INSTRUMENT_ID));
    assert_eq!(instrument.raw_symbol.as_str(), "BTCUSDT");
    assert_eq!(instrument.base_currency.code.as_str(), "BTC");
    assert_eq!(instrument.quote_currency.code.as_str(), "USDT");
    assert_eq!(instrument.settlement_currency.code.as_str(), "USDT");
    assert!(!instrument.is_inverse);
    assert_eq!(instrument.multiplier.as_decimal(), Decimal::ONE);
    assert_eq!(instrument.price_precision, 2);
    assert_eq!(instrument.price_increment.as_decimal(), tick);
    assert_eq!(instrument.size_precision, 3);
    assert_eq!(instrument.size_increment.as_decimal(), Decimal::new(1, 3));
    assert_eq!(instrument.lot_size, instrument.size_increment);
    assert_eq!(
        instrument.min_price.unwrap().as_decimal(),
        Decimal::new(10, 2)
    );
    assert_eq!(
        instrument.max_price.unwrap().as_decimal(),
        Decimal::from(1_000_000)
    );
    assert_eq!(
        instrument.min_quantity.unwrap().as_decimal(),
        Decimal::new(1, 3)
    );
    assert_eq!(
        instrument.max_quantity.unwrap().as_decimal(),
        Decimal::from(1_000)
    );
    assert_eq!(
        instrument.min_notional.unwrap().as_decimal(),
        Decimal::from(5)
    );
    assert_eq!(instrument.min_notional.unwrap().currency, Currency::USDT());
    assert_eq!(instrument.max_notional, None);
    assert_eq!(instrument.margin_init, Decimal::ONE);
    assert_eq!(instrument.margin_maint, Decimal::new(1, 1));
    assert_eq!(instrument.tick_scheme, None);
    assert_eq!(instrument.ts_event, instrument.ts_init);
    assert_eq!(
        instrument.info.as_ref().unwrap()["contract_type"],
        json!("PERPETUAL")
    );
}
