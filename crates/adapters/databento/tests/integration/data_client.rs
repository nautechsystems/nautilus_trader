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

use std::{ffi::c_char, num::NonZeroUsize, path::PathBuf, time::Duration};

use ahash::AHashMap;
use databento::dbn::{
    self, MappingInterval, SymbolMapping,
    decode::{DbnMetadata, DecodeRecord, dbn::Decoder},
    encode::dbn::AsyncMetadataEncoder,
};
use indexmap::IndexMap;
use nautilus_common::{
    clients::DataClient,
    live::runner::replace_data_event_sender,
    messages::{
        DataEvent, DataResponse,
        data::{
            RequestBars, RequestBookDeltas, RequestInstrument, RequestInstruments, RequestQuotes,
            RequestTrades, SubscribeBars, SubscribeBookDepth, SubscribeCustomData, SubscribeQuotes,
            SubscribeTrades, SubscriptionError,
        },
    },
    msgbus::{self, switchboard::get_custom_topic},
};
use nautilus_core::{DurationNanos, Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_databento::{
    data::{DatabentoDataClient, DatabentoDataClientConfig},
    factories::DatabentoDataClientFactory,
    types::{DatabentoImbalance, DatabentoStatistics},
};
use nautilus_model::{
    data::{BarType, CustomData, Data, DataType, NautilusDataType, OrderBookDelta, QuoteTick},
    enums::BookType,
    identifiers::{ClientId, InstrumentId, Venue, futures::FuturesYearDigits},
    types::{Price, Quantity},
};
use rstest::rstest;
use serde_json::json;
use time::macros::date;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

use crate::common::{
    TEST_DATASET, TEST_KEY, encode_dbn_records, imbalance_msg, instrument_def_msg, mbp1_msg,
    mock_historical::{serve_historical_post, serve_historical_posts},
    mock_server::MockLsgServer,
    publishers_path, statistics_msg, symbol_mapping_msg, test_data_path, trade_msg,
};

const PRICE_PRECISION_PARAM: &str = "price_precision";
const EVENT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
enum BatchKind {
    Quotes,
    Trades,
}

fn test_data_client_with(
    configure: impl FnOnce(&mut DatabentoDataClientConfig),
) -> (
    DatabentoDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(sender);

    let mut config = DatabentoDataClientConfig::new(TEST_KEY, publishers_path(), true, true);
    configure(&mut config);
    let client = DatabentoDataClient::new(
        ClientId::from("DATABENTO-TEST"),
        config,
        get_atomic_clock_realtime(),
    )
    .expect("test client should initialize");
    (client, receiver)
}

fn subscribe_quotes_cmd(params: Option<Params>) -> SubscribeQuotes {
    SubscribeQuotes::new(
        InstrumentId::from("ESM4.GLBX"),
        Some(ClientId::from("DATABENTO-TEST")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        params,
    )
}

fn subscribe_trades_cmd(params: Option<Params>) -> SubscribeTrades {
    SubscribeTrades::new(
        InstrumentId::from("ESM4.GLBX"),
        Some(ClientId::from("DATABENTO-TEST")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        params,
    )
}

fn subscribe_book_depth_cmd(
    instrument_id: InstrumentId,
    depth: Option<NonZeroUsize>,
) -> SubscribeBookDepth {
    SubscribeBookDepth::new(
        instrument_id,
        BookType::L2_MBP,
        Some(ClientId::from("DATABENTO-TEST")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        depth,
        true,
        None,
        None,
    )
}

async fn recv_event(rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> DataEvent {
    tokio::time::timeout(EVENT_TIMEOUT, rx.recv())
        .await
        .expect("timed out waiting for data event")
        .expect("data event channel closed")
}

fn parse_lsg_fields(line: &str) -> AHashMap<String, String> {
    line.trim()
        .split('|')
        .filter_map(|part| {
            let (k, v) = part.split_once('=')?;
            Some((k.to_owned(), v.to_owned()))
        })
        .collect()
}

/// Accepts `expected_connections` concurrent LSG connections, authenticates each, captures its
/// initial subscription line, completes `start_session`, streams mock records for the dataset,
/// holds each connection open until the client closes it, and returns `dataset -> subscription_line`.
async fn serve_lsg_batch_subscriptions(
    listener: TcpListener,
    expected_connections: usize,
    kind: BatchKind,
) -> AHashMap<String, String> {
    // Use publisher_id 2 (XNAS.ITCH -> XNAS) so decoded venues for GLBX and XCBO
    // must resolve from symbol_venue_map rather than falling back to publisher metadata.
    const OTHER_PUBLISHER_ID: u16 = 2;
    const BID_PRICE: i64 = 1_170_350_000;
    const ASK_PRICE: i64 = 1_170_400_000;

    let mut handles = Vec::with_capacity(expected_connections);

    for _ in 0..expected_connections {
        let (stream, _) = listener.accept().await.unwrap();
        stream.set_nodelay(true).unwrap();

        handles.push(tokio::spawn(async move {
            let mut stream = BufReader::new(stream);
            stream.write_all(b"lsg-test\n").await.unwrap();
            stream.write_all(b"cram=test-challenge\n").await.unwrap();
            stream.flush().await.unwrap();

            let mut auth_line = String::new();
            stream.read_line(&mut auth_line).await.unwrap();
            let auth_fields = parse_lsg_fields(&auth_line);
            let dataset = auth_fields["dataset"].clone();

            stream
                .write_all(b"success=1|session_id=test-session\n")
                .await
                .unwrap();
            stream.flush().await.unwrap();

            let mut sub_line = String::new();
            stream.read_line(&mut sub_line).await.unwrap();

            let mut start_line = String::new();
            stream.read_line(&mut start_line).await.unwrap();
            assert_eq!(start_line.trim(), "start_session");

            let metadata = dbn::MetadataBuilder::new()
                .dataset(dataset.clone())
                .start(1_000_000_000_u64)
                .schema(None)
                .stype_in(None)
                .stype_out(dbn::SType::InstrumentId)
                .build();
            let mut encoder = AsyncMetadataEncoder::new(&mut stream);
            encoder.encode(&metadata).await.unwrap();

            let symbols: &[(u32, &str)] = match dataset.as_str() {
                "GLBX.MDP3" => &[(1, "NQM4"), (2, "ESM4")],
                "OPRA.PILLAR" => &[(3, "SPY_OPTION")],
                other => panic!("unexpected dataset: {other}"),
            };

            for &(instrument_id, raw_symbol) in symbols {
                let mut mapping = symbol_mapping_msg(instrument_id, raw_symbol);
                mapping.hd.publisher_id = OTHER_PUBLISHER_ID;
                stream.write_all(mapping.as_ref()).await.unwrap();

                match kind {
                    BatchKind::Quotes => {
                        let mut quote = mbp1_msg(instrument_id, BID_PRICE, ASK_PRICE, b'A');
                        quote.hd.publisher_id = OTHER_PUBLISHER_ID;
                        stream.write_all(quote.as_ref()).await.unwrap();
                    }
                    BatchKind::Trades => {
                        let mut trade = trade_msg(instrument_id, BID_PRICE, 10);
                        trade.hd.publisher_id = OTHER_PUBLISHER_ID;
                        stream.write_all(trade.as_ref()).await.unwrap();
                    }
                }
            }

            stream.flush().await.unwrap();

            let mut trailing = Vec::new();
            stream.read_to_end(&mut trailing).await.unwrap();
            assert!(
                trailing.is_empty(),
                "unexpected trailing gateway bytes for {dataset}: {:?}",
                String::from_utf8_lossy(&trailing),
            );

            (dataset, sub_line)
        }));
    }

    let mut subscriptions = AHashMap::new();

    for handle in handles {
        let (dataset, sub_line) = handle.await.unwrap();
        subscriptions.insert(dataset, sub_line);
    }

    subscriptions
}

#[rstest]
fn test_live_data_client_factory_missing_publishers() {
    let client_id = ClientId::from("DATABENTO-001");
    let publishers_path = PathBuf::from("nonexistent_publishers.json");
    let clock = get_atomic_clock_realtime();

    let result = DatabentoDataClientFactory::create_live_data_client(
        client_id,
        TEST_KEY,
        publishers_path,
        false,
        true,
        clock,
    );

    assert!(result.is_err());
}

#[rstest]
fn test_config_base_url_overrides_default_to_none() {
    let config =
        DatabentoDataClientConfig::new(TEST_KEY, PathBuf::from("test_publishers.json"), true, true);

    assert!(config.historical_base_url.is_none());
    assert!(config.live_gateway_addr.is_none());
}

#[rstest]
fn test_historical_base_url_override_invalid_errors() {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(sender);

    let mut config = DatabentoDataClientConfig::new(TEST_KEY, publishers_path(), true, true);
    config.historical_base_url = Some("not a url".to_string());

    let result = DatabentoDataClient::new(
        ClientId::from("DATABENTO-TEST"),
        config,
        get_atomic_clock_realtime(),
    );

    assert!(result.is_err());
}

#[rstest]
#[case::quotes(NautilusDataType::QuoteTick, true)]
#[case::trades(NautilusDataType::TradeTick, true)]
#[case::bars_close(NautilusDataType::Bar, true)]
#[case::bars_open(NautilusDataType::Bar, false)]
#[tokio::test]
#[ignore = "Requires DATABENTO_API_KEY and GLBX.MDP3 historical access"]
async fn test_historical_request_list_live(
    #[case] kind: NautilusDataType,
    #[case] timestamp_on_close: bool,
) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);
    let api_key = std::env::var("DATABENTO_API_KEY").unwrap();

    let config =
        DatabentoDataClientConfig::new(api_key, publishers_path(), true, timestamp_on_close);
    let client_id = ClientId::from("DATABENTO-HISTORY");
    let client = DatabentoDataClient::new(client_id, config, get_atomic_clock_realtime()).unwrap();
    let mut ids = vec![
        InstrumentId::from("ESM4.GLBX"),
        InstrumentId::from("NQM4.GLBX"),
    ];
    let start = UnixNanos::from(1_717_423_200_000_000_000);

    let end = if kind == NautilusDataType::Bar {
        ids.truncate(1);
        start
    } else {
        start + DurationNanos::from_secs(1)
    };

    let request_id = UUID4::new();
    let params = Params::new([(PRICE_PRECISION_PARAM.to_owned(), json!(2))].into());
    let bar_type = "ESM4.GLBX-1-MINUTE-LAST-EXTERNAL"
        .parse::<BarType>()
        .unwrap();

    match kind {
        NautilusDataType::QuoteTick => client
            .request_quotes(RequestQuotes::new(
                ids.clone(),
                Some(start.to_datetime_utc()),
                Some(end.to_datetime_utc()),
                None,
                Some(client_id),
                request_id,
                UnixNanos::from(37),
                Some(params.clone()),
            ))
            .unwrap(),
        NautilusDataType::TradeTick => client
            .request_trades(RequestTrades::new(
                ids.clone(),
                Some(start.to_datetime_utc()),
                Some(end.to_datetime_utc()),
                None,
                Some(client_id),
                request_id,
                UnixNanos::from(37),
                Some(params.clone()),
            ))
            .unwrap(),
        NautilusDataType::Bar => client
            .request_bars(RequestBars::new(
                [bar_type],
                Some(start.to_datetime_utc()),
                Some(end.to_datetime_utc()),
                None,
                Some(client_id),
                request_id,
                UnixNanos::from(37),
                Some(params.clone()),
            ))
            .unwrap(),
        _ => panic!("unexpected live request kind"),
    }

    let event = tokio::time::timeout(Duration::from_secs(60), receiver.recv())
        .await
        .unwrap()
        .unwrap();

    let DataEvent::ResponseEnvelope(envelope) = event else {
        panic!("expected successful historical envelope, received {event:?}");
    };

    let response = envelope.response().unwrap();
    let (response_ids, rows) = match (kind, response) {
        (NautilusDataType::QuoteTick, DataResponse::Quotes(response)) => (
            response.instrument_ids.clone(),
            response
                .data
                .iter()
                .map(|row| (row.ts_init, row.instrument_id))
                .collect::<Vec<_>>(),
        ),
        (NautilusDataType::TradeTick, DataResponse::Trades(response)) => (
            response.instrument_ids.clone(),
            response
                .data
                .iter()
                .map(|row| (row.ts_init, row.instrument_id))
                .collect::<Vec<_>>(),
        ),
        (NautilusDataType::Bar, DataResponse::Bars(response)) => {
            let expected_event = if timestamp_on_close {
                start
            } else {
                start - DurationNanos::from_mins(1)
            };

            assert_eq!(response.bar_type, bar_type);
            assert_eq!(response.data.len(), 1);
            assert_eq!(response.data[0].bar_type, bar_type);
            assert_eq!(response.data[0].ts_init, start);
            assert_eq!(response.data[0].ts_event, expected_event);

            (
                vec![response.bar_type.instrument_id()],
                response
                    .data
                    .iter()
                    .map(|row| (row.ts_init, row.bar_type.instrument_id()))
                    .collect::<Vec<_>>(),
            )
        }
        _ => panic!("unexpected historical response variant"),
    };

    let mut actual_ids = rows.iter().map(|(_, id)| *id).collect::<Vec<_>>();
    actual_ids.sort_unstable();
    actual_ids.dedup();
    let mut expected_ids = ids.clone();
    expected_ids.sort_unstable();

    assert_eq!(envelope.correlation_id(), &request_id);
    assert!(envelope.completed());
    assert_eq!(envelope.sub_correlation_id(), None);
    assert_eq!(envelope.failure_reason(), None);
    assert_eq!(response.correlation_id(), &request_id);
    assert_eq!(response.client_id(), &client_id);
    assert_eq!(response.start(), Some(start));
    assert_eq!(response.end(), Some(end));
    assert_eq!(response.params(), Some(&params));
    assert_eq!(response_ids, ids);
    assert_eq!(actual_ids, expected_ids);
    assert!(rows.is_sorted());
    assert!(rows.iter().all(|(ts, _)| *ts >= start && *ts <= end));
    assert_eq!(
        receiver.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[case::quotes(true)]
#[case::trades(false)]
fn test_historical_request_lists_reject_limit_before_dispatch(#[case] quotes: bool) {
    let (client, _receiver) = test_data_client_with(|_| {});

    let ids = [
        InstrumentId::from("ESM4.GLBX"),
        InstrumentId::from("AAPL.EQUS"),
    ];

    let result = if quotes {
        client.request_quotes(RequestQuotes::new(
            ids,
            None,
            None,
            NonZeroUsize::new(5),
            None,
            UUID4::new(),
            UnixNanos::from(37),
            None,
        ))
    } else {
        client.request_trades(RequestTrades::new(
            ids,
            None,
            None,
            NonZeroUsize::new(5),
            None,
            UUID4::new(),
            UnixNanos::from(37),
            None,
        ))
    };

    assert_eq!(
        result.unwrap_err().to_string(),
        "A record limit is unsupported for multi-instrument requests"
    );
}

#[rstest]
#[case("EQUS", "EQUS.PLUS")]
#[case("GLBX", "EQUS.MINI")]
#[tokio::test]
async fn test_venue_dataset_map_overrides_default(#[case] venue: &str, #[case] dataset: &str) {
    let empty_def = encode_dbn_records::<dbn::InstrumentDefMsg>(
        &dbn::Metadata::builder()
            .dataset(dataset)
            .schema(Some(dbn::Schema::Definition))
            .start(1_000_000_000_u64)
            .stype_in(Some(dbn::SType::RawSymbol))
            .stype_out(dbn::SType::InstrumentId)
            .build(),
        &[],
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_historical_posts(
        listener,
        vec![("200 OK", empty_def.clone()), ("200 OK", empty_def)],
    ));

    let (client, mut receiver) = test_data_client_with(|config| {
        config.historical_base_url = Some(base_url);
        config.venue_dataset_map = IndexMap::from([(venue.to_string(), dataset.to_string())]);
    });

    let start_ns = UnixNanos::from(1_000_000_000);
    let end_ns = UnixNanos::from(2_000_000_000);
    let start = start_ns.to_datetime_utc();
    let end = end_ns.to_datetime_utc();

    // First request hits the overridden venue, second confirms an unrelated venue keeps its default
    for req_venue in [Venue::from(venue), Venue::from("XCBO")] {
        client
            .request_instruments(RequestInstruments::new(
                Some(start),
                Some(end),
                Some(client.client_id()),
                Some(req_venue),
                UUID4::new(),
                UnixNanos::from(37),
                None,
            ))
            .unwrap();
        assert!(matches!(
            recv_event(&mut receiver).await,
            DataEvent::ResponseEnvelope(_)
        ));
    }

    let requests = server.await.unwrap();
    let expected_start = start_ns.to_string();
    let expected_end = (end_ns + DurationNanos::new(1)).to_string();
    assert_eq!(requests[0]["dataset"], dataset);
    assert_eq!(requests[0]["symbols"], "ALL_SYMBOLS");
    assert_eq!(requests[0]["start"], expected_start);
    assert_eq!(requests[0]["end"], expected_end);
    assert!(!requests[0].contains_key("limit"));
    assert_eq!(requests[1]["dataset"], "OPRA.PILLAR");
    assert_eq!(requests[1]["symbols"], "ALL_SYMBOLS");
    assert_eq!(requests[1]["start"], expected_start);
    assert_eq!(requests[1]["end"], expected_end);
    assert!(!requests[1].contains_key("limit"));
}

#[rstest]
#[tokio::test]
async fn test_dataset_failure_preserves_successful_group_rows() {
    let ts = 1_717_423_200_000_000_000_u64;
    let mut quote = mbp1_msg(1, 5_000_000_000_000, 5_000_250_000_000, b'A');
    quote.hd.ts_event = ts;
    quote.ts_recv = ts;
    let metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Mbp1))
        .start(ts)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(vec![SymbolMapping {
            raw_symbol: "ESM6".to_string(),
            intervals: vec![MappingInterval {
                start_date: date!(2024 - 06 - 03),
                end_date: date!(2024 - 06 - 04),
                symbol: "1".to_string(),
            }],
        }])
        .build();
    let glbx_body = encode_dbn_records(&metadata, &[quote]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_historical_posts(
        listener,
        vec![
            ("200 OK", glbx_body),
            ("500 Internal Server Error", b"source unavailable".to_vec()),
        ],
    ));

    let (mut client, mut receiver) = test_data_client_with(|config| {
        config.historical_base_url = Some(base_url);
        config.futures_year_digits = FuturesYearDigits::One;
    });

    let first = InstrumentId::from("ESM6.GLBX");
    let second = InstrumentId::from("AAPL.EQUS");
    let start = UnixNanos::from(ts);
    let end = start + DurationNanos::from_secs(1);
    let request_id = UUID4::new();
    let params = Params::new([(PRICE_PRECISION_PARAM.to_owned(), json!(2))].into());
    let before = get_atomic_clock_realtime().get_time_ns();

    client
        .request_quotes(RequestQuotes::new(
            [first, second],
            Some(start.to_datetime_utc()),
            Some(end.to_datetime_utc()),
            None,
            Some(ClientId::from("HISTORY")),
            request_id,
            UnixNanos::from(31),
            Some(params.clone()),
        ))
        .unwrap();

    let DataEvent::RequestFailed(failure) = recv_event(&mut receiver).await else {
        panic!("expected failed dataset result");
    };

    let after = get_atomic_clock_realtime().get_time_ns();

    server.await.unwrap();
    client.disconnect().await.unwrap();

    assert_eq!(failure.request_id, request_id);
    assert!(
        failure.reason.contains("Dataset EQUS.MINI:")
            && failure.reason.contains("source unavailable"),
        "unexpected failure reason: {}",
        failure.reason
    );

    let Some(DataResponse::Quotes(response)) = failure.response else {
        panic!("expected successful sibling rows");
    };

    let expected_quote = QuoteTick::new(
        first,
        Price::from("5000.00"),
        Price::from("5000.25"),
        Quantity::from(100),
        Quantity::from(50),
        UnixNanos::from(ts),
        UnixNanos::from(ts),
    );

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, ClientId::from("HISTORY"));
    assert_eq!(response.instrument_ids, vec![first, second]);
    assert_eq!(response.start, Some(start));
    assert_eq!(response.end, Some(end));
    assert!(response.ts_init >= before && response.ts_init <= after);
    assert_eq!(response.data.as_ref(), &[expected_quote]);
    assert_eq!(response.params, Some(params));
    assert_eq!(
        receiver.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[tokio::test]
async fn test_book_reply_completes_after_all_partitioned_payloads() {
    let ts = 1_717_423_200_000_000_000_u64;

    let make_mbo = |instrument_id: u32, order_id: u64, seq: u32, ts_offset: u64| dbn::MboMsg {
        hd: dbn::RecordHeader::new::<dbn::MboMsg>(
            dbn::rtype::MBO,
            1,
            instrument_id,
            ts + ts_offset,
        ),
        order_id,
        price: 5_000_000_000_000,
        size: 10,
        flags: dbn::FlagSet::new(dbn::flags::LAST),
        channel_id: 1,
        action: b'A' as c_char,
        side: b'B' as c_char,
        ts_recv: ts + ts_offset,
        ts_in_delta: 0,
        sequence: seq,
    };

    let records = [
        make_mbo(1, 11, 1, 0),
        make_mbo(2, 19, 2, 1),
        make_mbo(1, 31, 3, 2),
    ];

    let metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Mbo))
        .start(ts)
        .stype_in(Some(dbn::SType::Parent))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(vec![
            SymbolMapping {
                raw_symbol: "ESM6".to_string(),
                intervals: vec![MappingInterval {
                    start_date: date!(2024 - 06 - 03),
                    end_date: date!(2024 - 06 - 04),
                    symbol: "1".to_string(),
                }],
            },
            SymbolMapping {
                raw_symbol: "ESU6".to_string(),
                intervals: vec![MappingInterval {
                    start_date: date!(2024 - 06 - 03),
                    end_date: date!(2024 - 06 - 04),
                    symbol: "2".to_string(),
                }],
            },
        ])
        .build();
    let body = encode_dbn_records(&metadata, &records);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_historical_post(listener, body));

    let (mut client, mut receiver) = test_data_client_with(|config| {
        config.historical_base_url = Some(base_url);
        config.futures_year_digits = FuturesYearDigits::One;
    });

    let root = UUID4::new();
    let params = Params::new([(PRICE_PRECISION_PARAM.to_owned(), json!(2))].into());
    client
        .request_book_deltas(RequestBookDeltas::new(
            InstrumentId::from("ES.FUT.GLBX"),
            Some(UnixNanos::from(ts).to_datetime_utc()),
            Some(UnixNanos::from(ts + 10).to_datetime_utc()),
            None,
            Some(ClientId::from("HISTORY")),
            root,
            UnixNanos::from(43),
            Some(params),
        ))
        .unwrap();

    let DataEvent::ResponseEnvelope(left) = recv_event(&mut receiver).await else {
        panic!("expected first envelope");
    };

    let DataEvent::ResponseEnvelope(right) = recv_event(&mut receiver).await else {
        panic!("expected final envelope");
    };

    server.await.unwrap();
    client.disconnect().await.unwrap();

    let Some(DataResponse::BookDeltas(left_payload)) = left.response() else {
        panic!("expected first book");
    };

    let Some(DataResponse::BookDeltas(right_payload)) = right.response() else {
        panic!("expected second book");
    };

    assert_eq!(
        (left.correlation_id(), right.correlation_id()),
        (&root, &root)
    );
    assert!(!left.completed());
    assert!(right.completed());
    assert_eq!(left_payload.instrument_id, InstrumentId::from("ESM6.GLBX"));
    assert_eq!(right_payload.instrument_id, InstrumentId::from("ESU6.GLBX"));
    let left_ids: Vec<u64> = left_payload
        .data
        .iter()
        .map(|d: &OrderBookDelta| d.order.order_id)
        .collect();
    let right_ids: Vec<u64> = right_payload
        .data
        .iter()
        .map(|d: &OrderBookDelta| d.order.order_id)
        .collect();
    assert_eq!(left_ids, vec![11, 31]);
    assert_eq!(right_ids, vec![19]);
    assert_eq!(
        receiver.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[case::intraday(1_782_302_400_000_000_001)]
#[case::midnight(1_782_259_200_000_000_000)]
#[case::day_end(1_782_345_599_999_999_999)]
#[tokio::test]
async fn test_seed_price_precision_includes_midnight(#[case] start: u64) {
    let path = test_data_path().join("test_data.definition.futures_contract.dbn.zst");
    let mut decoder = Decoder::from_zstd_file(path).unwrap();
    let mut def_metadata = decoder.metadata().clone();
    let record = decoder
        .decode_record::<dbn::InstrumentDefMsg>()
        .unwrap()
        .unwrap()
        .clone();
    def_metadata.symbols = vec!["ESU6".to_string()];
    def_metadata.mappings = vec![SymbolMapping {
        raw_symbol: "ESU6".to_string(),
        intervals: vec![MappingInterval {
            start_date: date!(2026 - 06 - 24),
            end_date: date!(2026 - 06 - 25),
            symbol: record.hd.instrument_id.to_string(),
        }],
    }];
    let def_body = encode_dbn_records(&def_metadata, std::slice::from_ref(&record));

    let mut quote = mbp1_msg(
        record.hd.instrument_id,
        5_000_000_000_000,
        5_000_250_000_000,
        b'A',
    );
    quote.hd.ts_event = start;
    quote.ts_recv = start;
    let quote_metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Mbp1))
        .start(start)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(def_metadata.mappings)
        .build();
    let quote_body = encode_dbn_records(&quote_metadata, &[quote]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_historical_posts(
        listener,
        vec![("200 OK", def_body), ("200 OK", quote_body)],
    ));

    let (client, mut receiver) = test_data_client_with(|config| {
        config.historical_base_url = Some(base_url);
        config.use_exchange_as_venue = false;
    });

    let instrument_id = InstrumentId::from("ESU26.GLBX");
    let end = UnixNanos::from(1_782_345_600_000_000_123);

    client
        .request_quotes(RequestQuotes::new(
            instrument_id,
            Some(UnixNanos::from(start).to_datetime_utc()),
            Some(end.to_datetime_utc()),
            None,
            None,
            UUID4::new(),
            UnixNanos::from(37),
            None,
        ))
        .unwrap();

    let DataEvent::ResponseEnvelope(envelope) = recv_event(&mut receiver).await else {
        panic!("expected quotes response envelope");
    };

    let requests = server.await.unwrap();

    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["dataset"], "GLBX.MDP3");
    assert_eq!(requests[0]["schema"], "definition");
    assert_eq!(requests[0]["symbols"], "ESU6");
    assert_eq!(requests[0]["start"], "1782259200000000000");
    assert_eq!(
        requests[0]["end"],
        (end + DurationNanos::new(1)).to_string()
    );
    assert!(!requests[0].contains_key("limit"));

    let Some(DataResponse::Quotes(response)) = envelope.response() else {
        panic!("expected Quotes response");
    };

    assert_eq!(response.data.len(), 1);
    assert_eq!(response.data[0].bid_price.precision, 2);
    assert_eq!(response.data[0].bid_price, Price::from("5000.00"));
}

#[rstest]
#[case::explicit(true)]
#[case::cached(false)]
#[tokio::test]
async fn test_seed_price_precision_skips_known_precision(#[case] explicit: bool) {
    let path = test_data_path().join("test_data.definition.futures_contract.dbn.zst");
    let mut decoder = Decoder::from_zstd_file(path).unwrap();
    let mut def_metadata = decoder.metadata().clone();
    let mut record = decoder
        .decode_record::<dbn::InstrumentDefMsg>()
        .unwrap()
        .unwrap()
        .clone();
    // Use non-default precision 3 (0.001) so cached precision cannot be confused with USD default 2
    record.min_price_increment = 1_000_000;
    let start = 1_782_302_400_000_000_001_u64;
    let end = 1_782_345_600_000_000_123_u64;
    def_metadata.symbols = vec!["ESU6".to_string()];
    def_metadata.mappings = vec![SymbolMapping {
        raw_symbol: "ESU6".to_string(),
        intervals: vec![MappingInterval {
            start_date: date!(2026 - 06 - 24),
            end_date: date!(2026 - 06 - 25),
            symbol: record.hd.instrument_id.to_string(),
        }],
    }];
    let def_body = encode_dbn_records(&def_metadata, std::slice::from_ref(&record));

    let mut quote = mbp1_msg(
        record.hd.instrument_id,
        5_000_000_000_000,
        5_000_250_000_000,
        b'A',
    );
    quote.hd.ts_event = start;
    quote.ts_recv = start;
    let quote_metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Mbp1))
        .start(start)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(def_metadata.mappings)
        .build();
    let quote_body = encode_dbn_records(&quote_metadata, &[quote]);

    let responses = if explicit {
        // First request uses explicit precision without seeding; a follow-up request with
        // no precision must still seed from definitions rather than reusing the override.
        vec![
            ("200 OK", quote_body.clone()),
            ("200 OK", def_body),
            ("200 OK", quote_body),
        ]
    } else {
        vec![("200 OK", def_body), ("200 OK", quote_body)]
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_historical_posts(listener, responses));

    let (client, mut receiver) = test_data_client_with(|config| {
        config.historical_base_url = Some(base_url);
        config.use_exchange_as_venue = false;
    });

    let instrument_id = InstrumentId::from("ESU26.GLBX");

    if !explicit {
        // Populate the precision cache via a prior instrument definition request
        client
            .request_instrument(RequestInstrument::new(
                instrument_id,
                Some(UnixNanos::from(start).to_datetime_utc()),
                Some(UnixNanos::from(end).to_datetime_utc()),
                None,
                UUID4::new(),
                UnixNanos::from(37),
                None,
            ))
            .unwrap();
        assert!(matches!(
            recv_event(&mut receiver).await,
            DataEvent::ResponseEnvelope(_)
        ));
    }

    let params =
        explicit.then(|| Params::new([(PRICE_PRECISION_PARAM.to_owned(), json!(5))].into()));
    client
        .request_quotes(RequestQuotes::new(
            instrument_id,
            Some(UnixNanos::from(start).to_datetime_utc()),
            Some(UnixNanos::from(end).to_datetime_utc()),
            None,
            None,
            UUID4::new(),
            UnixNanos::from(37),
            params,
        ))
        .unwrap();

    let DataEvent::ResponseEnvelope(envelope) = recv_event(&mut receiver).await else {
        panic!("expected quotes response envelope");
    };

    let Some(DataResponse::Quotes(response)) = envelope.response() else {
        panic!("expected Quotes response");
    };

    if explicit {
        assert_eq!(response.data[0].bid_price.precision, 5);

        // Verify the explicit override stayed local and did not populate the precision cache
        client
            .request_quotes(RequestQuotes::new(
                instrument_id,
                Some(UnixNanos::from(start).to_datetime_utc()),
                Some(UnixNanos::from(end).to_datetime_utc()),
                None,
                None,
                UUID4::new(),
                UnixNanos::from(38),
                None,
            ))
            .unwrap();

        let DataEvent::ResponseEnvelope(followup) = recv_event(&mut receiver).await else {
            panic!("expected follow-up quotes response envelope");
        };

        let Some(DataResponse::Quotes(followup_response)) = followup.response() else {
            panic!("expected follow-up Quotes response");
        };

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0]["schema"], "mbp-1");
        assert_eq!(requests[1]["schema"], "definition");
        assert_eq!(requests[2]["schema"], "mbp-1");
        assert_eq!(followup_response.data[0].bid_price.precision, 3);
    } else {
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["schema"], "definition");
        assert_eq!(requests[1]["schema"], "mbp-1");
        assert_eq!(response.data[0].bid_price.precision, 3);
    }
}

#[rstest]
#[case::quotes(false, true, false)]
#[case::bars_close(true, true, false)]
#[case::bars_open(true, false, false)]
#[case::bars_default_start(true, true, true)]
#[tokio::test]
async fn test_historical_request_sends_inclusive_bounds(
    #[case] bars: bool,
    #[case] timestamp_on_close: bool,
    #[case] missing_start: bool,
) {
    let filename = if bars {
        "test_data.ohlcv-1m.dbn.zst"
    } else {
        "test_data.mbp-1.dbn.zst"
    };

    let path = test_data_path().join(filename);
    let decoder = Decoder::from_zstd_file(path).unwrap();
    let mut metadata = decoder.metadata().clone();
    metadata.dataset = "GLBX.MDP3".to_owned();
    let body = encode_dbn_records::<dbn::Mbp1Msg>(&metadata, &[]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_historical_post(listener, body));

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);

    let mut config =
        DatabentoDataClientConfig::new(TEST_KEY, publishers_path(), true, timestamp_on_close);
    config.historical_base_url = Some(base_url);
    let client_id = ClientId::from("DATABENTO-BOUNDS");
    let client = DatabentoDataClient::new(client_id, config, get_atomic_clock_realtime()).unwrap();
    let id = InstrumentId::from("ESM4.GLBX");
    let start = UnixNanos::from(1_717_423_200_000_000_000);
    let request_start = (!missing_start).then_some(start);
    let end = start + DurationNanos::from_secs(60) + DurationNanos::new(123);
    let request_id = UUID4::new();
    let params = Params::new([(PRICE_PRECISION_PARAM.to_owned(), json!(2))].into());

    if bars {
        let bar_type = "ESM4.GLBX-1-MINUTE-LAST-EXTERNAL"
            .parse::<BarType>()
            .unwrap();
        client
            .request_bars(RequestBars::new(
                bar_type,
                request_start.map(|timestamp| timestamp.to_datetime_utc()),
                Some(end.to_datetime_utc()),
                None,
                Some(client_id),
                request_id,
                UnixNanos::from(37),
                Some(params.clone()),
            ))
            .unwrap();
    } else {
        client
            .request_quotes(RequestQuotes::new(
                id,
                request_start.map(|timestamp| timestamp.to_datetime_utc()),
                Some(end.to_datetime_utc()),
                None,
                Some(client_id),
                request_id,
                UnixNanos::from(37),
                Some(params.clone()),
            ))
            .unwrap();
    }

    let DataEvent::ResponseEnvelope(envelope) = recv_event(&mut receiver).await else {
        panic!("expected completed response");
    };

    let response = envelope.response().unwrap();
    let fields = server.await.unwrap();

    let offset = if bars {
        DurationNanos::from_secs(60)
    } else {
        DurationNanos::new(0)
    };

    let expected_start = if missing_start {
        UnixNanos::from(1_717_372_800_000_000_000)
    } else {
        start
    };

    assert_eq!(fields["dataset"], "GLBX.MDP3");
    assert_eq!(fields["schema"], if bars { "ohlcv-1m" } else { "mbp-1" });
    assert_eq!(fields["symbols"], "ESM4");
    assert_eq!(fields["start"], (expected_start - offset).to_string());
    assert_eq!(
        fields["end"],
        (end - offset + DurationNanos::new(1)).to_string()
    );
    assert_eq!(envelope.correlation_id(), &request_id);
    assert!(envelope.completed());
    assert_eq!(envelope.failure_reason(), None);
    assert_eq!(response.start(), request_start);
    assert_eq!(response.end(), Some(end));
    assert_eq!(response.client_id(), &client_id);
    assert_eq!(response.params(), Some(&params));
    assert_eq!(response.record_count(), Some(0));
}

#[rstest]
#[tokio::test]
async fn test_bar_list_reports_exact_full_types_and_continues_after_invalid_member() {
    let server = MockLsgServer::new(TEST_DATASET).await;
    server.authenticate();
    let sub1 = server.expect_subscription_line();
    server.start();
    let sub2 = server.expect_subscription_line();
    let trailing = server.expect_eof();

    let (mut client, _receiver) = test_data_client_with(|config| {
        config.live_gateway_addr = Some(server.addr());
        config.futures_year_digits = FuturesYearDigits::One;
    });

    let first = BarType::from("ESM4.GLBX-1-SECOND-LAST-EXTERNAL");
    let invalid = BarType::from("ESM4.GLBX-5-MINUTE-LAST-EXTERNAL");
    let last = BarType::from("ESM4.GLBX-1-MINUTE-LAST-EXTERNAL");

    let command = SubscribeBars::new(
        [first, invalid, last],
        Some(client.client_id()),
        None,
        UUID4::new(),
        UnixNanos::from(17),
        Some(UUID4::new()),
        None,
    );

    let error = client.subscribe_bars(command).unwrap_err();
    let partial = error.downcast_ref::<SubscriptionError>().unwrap();
    assert_eq!(partial.bar_types_accepted, vec![first, last]);
    assert_eq!(partial.instrument_ids_accepted, Vec::<InstrumentId>::new());

    let line1 = parse_lsg_fields(
        &tokio::time::timeout(EVENT_TIMEOUT, sub1)
            .await
            .unwrap()
            .unwrap(),
    );
    let line2 = parse_lsg_fields(
        &tokio::time::timeout(EVENT_TIMEOUT, sub2)
            .await
            .unwrap()
            .unwrap(),
    );

    assert_eq!(line1["schema"], "ohlcv-1s");
    assert_eq!(line1["stype_in"], "raw_symbol");
    assert_eq!(line1["symbols"], "ESM4");
    assert!(!line1.contains_key("start"));
    assert_eq!(line1.get("snapshot").map(String::as_str), Some("0"));
    assert_eq!(line2["schema"], "ohlcv-1m");
    assert_eq!(line2["stype_in"], "raw_symbol");
    assert_eq!(line2["symbols"], "ESM4");
    assert!(!line2.contains_key("start"));
    assert_eq!(line2.get("snapshot").map(String::as_str), Some("0"));

    client.disconnect().await.unwrap();

    let trailing = tokio::time::timeout(EVENT_TIMEOUT, trailing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        trailing.is_empty(),
        "unexpected trailing gateway bytes: {:?}",
        String::from_utf8_lossy(&trailing),
    );
    server.stop().await;
}

#[rstest]
#[case::quotes(BatchKind::Quotes, "mbp-1")]
#[case::trades(BatchKind::Trades, "trades")]
#[tokio::test]
async fn test_batch_subscriptions_send_one_subscription_per_dataset(
    #[case] kind: BatchKind,
    #[case] expected_schema: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(serve_lsg_batch_subscriptions(listener, 2, kind));

    let (mut client, mut receiver) = test_data_client_with(|config| {
        config.live_gateway_addr = Some(addr);
        config.futures_year_digits = FuturesYearDigits::One;
    });

    let first = InstrumentId::from("ESM4.GLBX");
    let second = InstrumentId::from("NQM4.GLBX");
    let third = InstrumentId::from("SPY_OPTION.XCBO");
    let params = Params::new([(PRICE_PRECISION_PARAM.to_string(), json!(5))].into());

    match kind {
        BatchKind::Quotes => {
            let command = subscribe_quotes_cmd(Some(params))
                .with_instrument_ids([second, third, first, second]);
            let original = serde_json::to_value(&command).unwrap();
            client.subscribe_quotes(command.clone()).unwrap();
            assert_eq!(serde_json::to_value(command).unwrap(), original);
        }
        BatchKind::Trades => {
            let command = subscribe_trades_cmd(Some(params))
                .with_instrument_ids([second, third, first, second]);
            let original = serde_json::to_value(&command).unwrap();
            client.subscribe_trades(command.clone()).unwrap();
            assert_eq!(serde_json::to_value(command).unwrap(), original);
        }
    }

    let mut received_ids = Vec::with_capacity(3);

    for _ in 0..3 {
        match (kind, recv_event(&mut receiver).await) {
            (BatchKind::Quotes, DataEvent::Data(Data::Quote(quote))) => {
                assert_eq!(quote.bid_price, Price::from("1.17035"));
                assert_eq!(quote.ask_price, Price::from("1.17040"));
                assert_eq!(quote.bid_price.precision, 5);
                assert_eq!(quote.ask_price.precision, 5);
                received_ids.push(quote.instrument_id);
            }
            (BatchKind::Trades, DataEvent::Data(Data::Trade(trade))) => {
                assert_eq!(trade.price, Price::from("1.17035"));
                assert_eq!(trade.price.precision, 5);
                received_ids.push(trade.instrument_id);
            }
            (_, other) => panic!("unexpected data event: {other:?}"),
        }
    }

    client.disconnect().await.unwrap();

    let subscriptions = tokio::time::timeout(EVENT_TIMEOUT, server)
        .await
        .unwrap()
        .unwrap();

    received_ids.sort();
    let mut expected_ids = vec![first, second, third];
    expected_ids.sort();
    assert_eq!(received_ids, expected_ids);

    assert_eq!(subscriptions.len(), 2);
    let glbx = parse_lsg_fields(&subscriptions["GLBX.MDP3"]);
    let opra = parse_lsg_fields(&subscriptions["OPRA.PILLAR"]);
    assert_eq!(glbx["schema"], expected_schema);
    assert_eq!(glbx["stype_in"], "raw_symbol");
    assert_eq!(glbx["symbols"], "NQM4,ESM4");
    assert!(!glbx.contains_key("start"));
    assert_eq!(glbx.get("snapshot").map(String::as_str), Some("0"));
    assert_eq!(opra["schema"], expected_schema);
    assert_eq!(opra["stype_in"], "raw_symbol");
    assert_eq!(opra["symbols"], "SPY_OPTION");
    assert!(!opra.contains_key("start"));
    assert_eq!(opra.get("snapshot").map(String::as_str), Some("0"));
}

#[rstest]
#[case::statistics("DatabentoStatistics", "statistics")]
#[case::imbalance("DatabentoImbalance", "imbalance")]
#[tokio::test]
async fn test_subscribe_custom_data_delivers_matching_topic(
    #[case] type_name: &str,
    #[case] expected_schema: &str,
) {
    let server = MockLsgServer::new(TEST_DATASET).await;
    server.authenticate();
    let sub_line = server.expect_subscription_line();
    server.start();
    server.send_record(symbol_mapping_msg(1, "ESM4"));
    server.send_record(instrument_def_msg(1, b'F'));
    if type_name == "DatabentoStatistics" {
        server.send_record(statistics_msg(1));
    } else {
        server.send_record(imbalance_msg(1));
    }

    let trailing = server.expect_eof();

    let (mut client, mut receiver) = test_data_client_with(|config| {
        config.live_gateway_addr = Some(server.addr());
        config.use_exchange_as_venue = false;
        config.futures_year_digits = FuturesYearDigits::One;
    });

    let subscribed = DataType::new(type_name, None, Some("ESM4.GLBX".to_string()));

    let command = SubscribeCustomData::new(
        Some(ClientId::from("DATABENTO-TEST")),
        None,
        subscribed.clone(),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe(command).unwrap();

    let fields = parse_lsg_fields(
        &tokio::time::timeout(EVENT_TIMEOUT, sub_line)
            .await
            .unwrap()
            .unwrap(),
    );
    assert_eq!(fields["schema"], expected_schema);
    assert_eq!(fields["stype_in"], "raw_symbol");
    assert_eq!(fields["symbols"], "ESM4");
    assert!(!fields.contains_key("start"));
    assert_eq!(fields.get("snapshot").map(String::as_str), Some("0"));

    // Skip the instrument definition emitted before the custom data record
    assert!(matches!(
        recv_event(&mut receiver).await,
        DataEvent::Data(Data::Instrument(_))
    ));

    let DataEvent::Data(Data::Custom(custom)) = recv_event(&mut receiver).await else {
        panic!("expected custom data event");
    };

    assert_eq!(custom.data_type, subscribed);
    assert_eq!(
        get_custom_topic(&custom.data_type),
        get_custom_topic(&subscribed)
    );
    assert_eq!(custom.data_type.identifier(), Some("ESM4.GLBX"));

    if type_name == "DatabentoStatistics" {
        assert!(custom.data.as_any().is::<DatabentoStatistics>());
    } else {
        assert!(custom.data.as_any().is::<DatabentoImbalance>());
    }

    // Verify msgbus routing delivers only the subscribed instrument's topic
    let other = DataType::new(type_name, None, Some("ESU4.GLBX".to_string()));
    let handler = msgbus::stubs::get_message_saving_handler::<CustomData>(None);
    msgbus::subscribe_any(get_custom_topic(&subscribed).into(), handler.clone(), None);
    msgbus::publish_any(get_custom_topic(&custom.data_type), &custom);
    msgbus::publish_any(get_custom_topic(&other), &custom);

    let received = msgbus::stubs::get_saved_messages::<CustomData>(&handler);
    assert_eq!(received, vec![custom]);

    client.disconnect().await.unwrap();

    let trailing = tokio::time::timeout(EVENT_TIMEOUT, trailing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        trailing.is_empty(),
        "unexpected trailing gateway bytes: {:?}",
        String::from_utf8_lossy(&trailing),
    );
    server.stop().await;
}

#[rstest]
#[case::default_depth(None)]
#[case::depth_ten(NonZeroUsize::new(10))]
#[tokio::test]
async fn test_subscribe_book_depth_sends_mbp10_subscription(#[case] depth: Option<NonZeroUsize>) {
    let server = MockLsgServer::new(TEST_DATASET).await;
    server.authenticate();
    let sub_line = server.expect_subscription_line();
    server.start();
    let trailing = server.expect_eof();

    let (mut client, _receiver) = test_data_client_with(|config| {
        config.live_gateway_addr = Some(server.addr());
        config.futures_year_digits = FuturesYearDigits::One;
    });

    client
        .subscribe_book_depth(subscribe_book_depth_cmd(
            InstrumentId::from("ESM4.GLBX"),
            depth,
        ))
        .unwrap();

    let fields = parse_lsg_fields(
        &tokio::time::timeout(EVENT_TIMEOUT, sub_line)
            .await
            .unwrap()
            .unwrap(),
    );
    assert_eq!(fields["schema"], "mbp-10");
    assert_eq!(fields["stype_in"], "raw_symbol");
    assert_eq!(fields["symbols"], "ESM4");
    assert!(!fields.contains_key("start"));
    assert_eq!(fields.get("snapshot").map(String::as_str), Some("0"));

    client.disconnect().await.unwrap();

    let trailing = tokio::time::timeout(EVENT_TIMEOUT, trailing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        trailing.is_empty(),
        "unexpected trailing gateway bytes: {:?}",
        String::from_utf8_lossy(&trailing),
    );
    server.stop().await;
}
