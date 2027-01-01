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
    ffi::c_char, fmt::Debug, io::ErrorKind, net::TcpListener as StdTcpListener, process::Command,
    time::Duration,
};
#[cfg(target_os = "linux")]
use std::{fs, sync::Arc};

use ahash::AHashSet;
use databento::dbn::{
    self, MappingInterval, SymbolMapping,
    decode::{DbnMetadata, DecodeRecord},
    encode::DbnEncodable,
};
use nautilus_core::{consts::NAUTILUS_USER_AGENT, time::get_atomic_clock_realtime};
#[cfg(feature = "live")]
use nautilus_databento::factories::DatabentoHistoricalClientFactory;
use nautilus_databento::{
    common::Credential,
    historical::{DatabentoHistoricalClient, RangeQueryParams},
};
use nautilus_model::{
    data::QuoteTick,
    enums::BarAggregation,
    identifiers::{InstrumentId, Symbol, Venue, futures::FuturesYearDigits},
    instruments::Instrument,
    types::{Price, Quantity},
};
use rstest::rstest;
use time::macros::date;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
};

use crate::common::{
    encode_dbn_records,
    mock_historical::{read_http_headers, serve_dbn_response, serve_dbn_responses},
    publishers_path, str_to_cchar_array, test_data_path,
};

const REDIRECT_TEST_ORIGIN: &str = "NAUTILUS_TEST_DATABENTO_HISTORICAL_ORIGIN";

fn test_api_key() -> String {
    "test-000000000000000000000000000".to_string()
}

fn historical_client_with_base_url(base_url: &str) -> DatabentoHistoricalClient {
    DatabentoHistoricalClient::new_with_base_url(
        Credential::new(test_api_key()),
        publishers_path(),
        get_atomic_clock_realtime(),
        false,
        base_url,
    )
    .unwrap()
}

fn mbo_record(action: c_char, flags: u8, sequence: u32) -> dbn::MboMsg {
    let ts_event = 1_609_160_400_000_000_000;

    dbn::MboMsg {
        hd: dbn::RecordHeader::new::<dbn::MboMsg>(dbn::rtype::MBO, 1, 1, ts_event),
        order_id: u64::from(sequence),
        price: 4_800_250_000_000,
        size: 2,
        flags: dbn::FlagSet::new(flags),
        channel_id: 1,
        action,
        side: b'A' as c_char,
        ts_recv: ts_event,
        ts_in_delta: 0,
        sequence,
    }
}

fn encode_mbo_response(records: &[dbn::MboMsg]) -> Vec<u8> {
    let metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Mbo))
        .start(1_609_160_400_000_000_000)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .symbols(vec!["ESM4".to_string()])
        .mappings(vec![SymbolMapping {
            raw_symbol: "ESM4".to_string(),
            intervals: vec![MappingInterval {
                start_date: date!(2020 - 12 - 28),
                end_date: date!(2020 - 12 - 29),
                symbol: "1".to_string(),
            }],
        }])
        .build();
    encode_dbn_records(&metadata, records)
}

#[cfg(feature = "live")]
#[rstest]
fn test_historical_client_factory() {
    let clock = get_atomic_clock_realtime();

    let result =
        DatabentoHistoricalClientFactory::create(test_api_key(), publishers_path(), false, clock);

    assert!(result.is_ok());
}

#[rstest]
fn test_new_with_base_url_rejects_invalid_url() {
    let err = DatabentoHistoricalClient::new_with_base_url(
        Credential::new(test_api_key()),
        publishers_path(),
        get_atomic_clock_realtime(),
        false,
        "://invalid",
    )
    .expect_err("expected invalid base URL to fail");
    let err_msg = format!("{err}");

    assert!(
        err_msg.contains("Failed to parse Databento Historical API base URL"),
        "unexpected error message: {err_msg}",
    );
}

#[rstest]
#[case("302 Found")]
#[case("307 Temporary Redirect")]
#[tokio::test]
async fn test_custom_historical_rejects_redirect(#[case] status: &str) {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let location = format!("http://{}/", origin.local_addr().unwrap());
    let destination = redirect_destination();
    let mut child = redirect_client_command();
    child.env(REDIRECT_TEST_ORIGIN, location);

    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            async {
                let (stream, _) = origin.accept().await.unwrap();
                serve_redirect(stream, status, &destination).await;
            },
            run_redirect_client(child),
        );
    })
    .await
    .unwrap();

    assert_eq!(
        destination.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
}

// The Linux certificate verifier can load isolated roots from SSL_CERT_FILE
#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_default_historical_rejects_redirect() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let destination = redirect_destination();
    let gateway = "hist.databento.com";
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec![gateway.to_string()]).unwrap();
    let roots = tempfile::NamedTempFile::new().unwrap();
    fs::write(roots.path(), cert.pem()).unwrap();
    let identity = rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der());
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert.der().clone()], identity.into())
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));

    let mut child = redirect_client_command();
    child
        .env(REDIRECT_TEST_ORIGIN, "")
        .env(
            "HTTPS_PROXY",
            format!("http://{}", proxy.local_addr().unwrap()),
        )
        .env("SSL_CERT_FILE", roots.path())
        .env_remove("SSL_CERT_DIR");

    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run_redirect_client(child), async {
            let (mut stream, _) = proxy.accept().await.unwrap();
            let request = read_http_headers(&mut stream).await;
            assert!(request.starts_with(&format!("CONNECT {gateway}:443 HTTP/1.1\r\n")));
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let stream = acceptor.accept(stream).await.unwrap();
            serve_redirect(stream, "302 Found", &destination).await;
        },);
    })
    .await
    .unwrap();

    assert_eq!(
        destination.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
}

#[ignore = "runs only in the Historical redirect test subprocess"]
#[tokio::test]
async fn historical_redirect_client() {
    let Ok(base_url) = std::env::var(REDIRECT_TEST_ORIGIN) else {
        return;
    };

    let client = if base_url.is_empty() {
        assert!(
            std::env::var("HTTPS_PROXY").is_ok_and(|proxy| proxy.starts_with("http://127.0.0.1:"))
        );
        DatabentoHistoricalClient::new(
            Credential::new(test_api_key()),
            publishers_path(),
            get_atomic_clock_realtime(),
            false,
        )
        .unwrap()
    } else {
        historical_client_with_base_url(&base_url)
    };

    assert_redirect_error(&client).await;
}

fn redirect_client_command() -> Command {
    let mut child = Command::new(std::env::current_exe().unwrap());

    // Reqwest disables environment proxies under CGI
    child
        .args([
            "--exact",
            "historical::historical_redirect_client",
            "--ignored",
        ])
        .env_remove("REQUEST_METHOD")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("no_proxy")
        .env("NO_PROXY", "127.0.0.1");
    child
}

async fn run_redirect_client(mut child: Command) {
    let output = tokio::task::spawn_blocking(move || child.output().unwrap())
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn redirect_destination() -> StdTcpListener {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

async fn assert_redirect_error(client: &DatabentoHistoricalClient) {
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        client.get_dataset_range("GLBX.MDP3"),
    )
    .await
    .expect("Historical request timed out")
    .expect_err("Historical request accepted a redirect");
    assert!(
        error
            .to_string()
            .contains("Databento Historical API redirects are disabled"),
        "{error}",
    );
}

async fn serve_redirect(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    status: &str,
    destination: &StdTcpListener,
) {
    let request = read_http_headers(&mut stream).await;
    assert!(
        request.starts_with("GET /v0/metadata.get_dataset_range?dataset=GLBX.MDP3 HTTP/1.1\r\n")
    );
    assert!(
        request
            .to_ascii_lowercase()
            .contains("\r\nauthorization: basic ")
    );
    let user_agent = request
        .lines()
        .filter_map(|line| line.split_once(": "))
        .find_map(|(name, value)| name.eq_ignore_ascii_case("user-agent").then_some(value))
        .expect("Historical request includes a user-agent");
    assert!(user_agent.starts_with("Databento/"));
    assert!(user_agent.ends_with(NAUTILUS_USER_AGENT));
    let response = format!(
        "HTTP/1.1 {status}\r\nLocation: http://{}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        destination.local_addr().unwrap(),
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_get_range_order_book_deltas_preserves_boundaries_and_drains_end() {
    let last = dbn::flags::LAST;
    let body = encode_mbo_response(&[
        mbo_record(b'C' as c_char, 0, 1),
        mbo_record(b'N' as c_char, last, 2),
        mbo_record(b'C' as c_char, 0, 3),
    ]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_dbn_response(listener, body));
    let client = historical_client_with_base_url(&base_url);

    let deltas = client
        .get_range_order_book_deltas(RangeQueryParams {
            dataset: "GLBX.MDP3".to_string(),
            symbols: vec!["ESM4".to_string()],
            start: 1_609_160_000_000_000_000.into(),
            end: Some(1_609_161_000_000_000_000.into()),
            limit: None,
            price_precision: Some(2),
        })
        .await
        .unwrap();

    server.await.unwrap();

    assert_eq!(deltas.len(), 2);
    assert_eq!(deltas[0].instrument_id, InstrumentId::from("ESM24.GLBX"));
    assert_eq!(deltas[0].order.order_id, 1);
    assert_eq!(deltas[0].flags, last);
    assert_eq!(deltas[0].sequence, 1);
    assert_eq!(deltas[1].instrument_id, InstrumentId::from("ESM24.GLBX"));
    assert_eq!(deltas[1].order.order_id, 3);
    assert_eq!(deltas[1].flags, 0);
    assert_eq!(deltas[1].sequence, 3);
}

async fn request_debug(schema: dbn::Schema, metadata: &dbn::Metadata, body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_dbn_response(listener, body));
    let client = historical_client_with_base_url(&base_url);

    let params = RangeQueryParams {
        dataset: metadata.dataset.clone(),
        symbols: vec!["ESM4".to_string()],
        start: 1_609_160_000_000_000_000.into(),
        end: Some(1_609_161_000_000_000_000.into()),
        limit: None,
        price_precision: Some(2),
    };

    let (count, output) = match schema {
        dbn::Schema::Definition => debug(client.get_range_instruments(params).await),
        dbn::Schema::Mbo => debug(client.get_range_order_book_deltas(params).await),
        dbn::Schema::Mbp10 => debug(client.get_range_order_book_depth(params, None).await),
        dbn::Schema::Mbp1 => debug(client.get_range_quotes(params, None).await),
        dbn::Schema::Trades => debug(client.get_range_trades(params, None).await),
        dbn::Schema::Ohlcv1S => debug(
            client
                .get_range_bars(params, BarAggregation::Second, true)
                .await,
        ),
        dbn::Schema::Imbalance => debug(client.get_range_imbalance(params).await),
        dbn::Schema::Statistics => debug(client.get_range_statistics(params).await),
        dbn::Schema::Status => debug(client.get_range_status(params).await),
        _ => unreachable!("no request for {schema}"),
    };

    server.await.unwrap();
    assert!(count > 0);
    output
}

fn debug<T: Debug>(result: anyhow::Result<Vec<T>>) -> (usize, String) {
    let records = result.unwrap();
    (records.len(), format!("{records:?}"))
}

#[rstest]
#[case(
    dbn::InstrumentDefMsg::default(),
    "definition.option",
    dbn::Schema::Definition
)]
#[case(dbn::MboMsg::default(), "mbo", dbn::Schema::Mbo)]
#[case(dbn::Mbp10Msg::default(), "mbp-10", dbn::Schema::Mbp10)]
#[case(dbn::Mbp1Msg::default(), "mbp-1", dbn::Schema::Mbp1)]
#[case(dbn::TradeMsg::default(), "trades", dbn::Schema::Trades)]
#[case(
    dbn::OhlcvMsg::default_for_schema(dbn::Schema::Ohlcv1S),
    "ohlcv-1s",
    dbn::Schema::Ohlcv1S
)]
#[case(dbn::ImbalanceMsg::default(), "imbalance", dbn::Schema::Imbalance)]
#[case(dbn::StatMsg::default(), "statistics", dbn::Schema::Statistics)]
#[case(dbn::StatusMsg::default(), "status", dbn::Schema::Status)]
#[tokio::test]
async fn test_historical_records_with_ts_out<T>(
    #[case] _record: T,
    #[case] fixture: &str,
    #[case] schema: dbn::Schema,
) where
    T: DbnEncodable + dbn::v3::HasRType + dbn::RecordMut + Clone,
    dbn::WithTsOut<T>: DbnEncodable,
{
    let path = test_data_path().join(format!("test_data.{fixture}.dbn.zst"));
    let decoder = dbn::decode::dbn::Decoder::from_zstd_file(path).unwrap();
    let mut metadata = decoder.metadata().clone();
    let records = decoder.decode_records::<T>().unwrap();

    let raw_symbol = if schema == dbn::Schema::Definition {
        "ESU6 C9600"
    } else {
        "ESM4"
    };

    metadata.mappings = records
        .iter()
        .map(|record| dbn::Record::instrument_id(record))
        .collect::<AHashSet<_>>()
        .into_iter()
        .map(|instrument_id| SymbolMapping {
            raw_symbol: raw_symbol.to_string(),
            intervals: vec![MappingInterval {
                start_date: date!(2020 - 01 - 01),
                end_date: date!(2030 - 01 - 01),
                symbol: instrument_id.to_string(),
            }],
        })
        .collect();

    let original = encode_dbn_records(&metadata, &records);
    metadata.ts_out = true;
    let records: Vec<_> = records
        .into_iter()
        .map(|record| dbn::WithTsOut::new(record, 1_609_160_400_000_000_001))
        .collect();
    let replay = encode_dbn_records(&metadata, &records);

    let actual = request_debug(schema, &metadata, replay).await;
    let expected = request_debug(schema, &metadata, original).await;

    assert_eq!(actual, expected);
}

#[rstest]
#[tokio::test]
async fn test_get_range_trades_rejects_record_type_mismatch() {
    let body = encode_mbo_response(&[mbo_record(b'C' as c_char, 0, 1)]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_dbn_response(listener, body));
    let client = historical_client_with_base_url(&base_url);

    let error = client
        .get_range_trades(
            RangeQueryParams {
                dataset: "GLBX.MDP3".to_string(),
                symbols: vec!["ESM4".to_string()],
                start: 1_609_160_000_000_000_000.into(),
                end: Some(1_609_161_000_000_000_000.into()),
                limit: None,
                price_precision: Some(2),
            },
            None,
        )
        .await
        .unwrap_err();

    server.await.unwrap();

    assert!(error.to_string().contains("incorrect rtype"), "{error}");
}

#[rstest]
#[tokio::test]
async fn test_definition_precision_batch_merges_and_last_symbol_wins() {
    let path = test_data_path().join("test_data.definition.equity.dbn.zst");
    let mut decoder = dbn::decode::dbn::Decoder::from_zstd_file(path).unwrap();
    let template = decoder
        .decode_record::<dbn::InstrumentDefMsg>()
        .unwrap()
        .unwrap()
        .clone();

    let mut first = template.clone();
    first.hd.publisher_id = 1; // GLBX
    first.hd.instrument_id = 1;
    first.raw_symbol = str_to_cchar_array("FIRST");
    first.min_price_increment = 1_000_000; // 0.001 -> precision 3

    let mut second = template.clone();
    second.hd.publisher_id = 2; // XNAS
    second.hd.instrument_id = 2;
    second.raw_symbol = str_to_cchar_array("SECOND");
    second.min_price_increment = 10_000; // 0.00001 -> precision 5

    let mut latest = template;
    latest.hd.publisher_id = 2; // XNAS (distinct venue from FIRST.GLBX)
    latest.hd.instrument_id = 3;
    latest.raw_symbol = str_to_cchar_array("FIRST");
    latest.min_price_increment = 100; // 0.0000001 -> precision 7

    let ts = first.ts_recv;
    let metadata = dbn::Metadata::builder()
        .dataset("XNAS.ITCH")
        .schema(Some(dbn::Schema::Definition))
        .start(ts)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(vec![
            SymbolMapping {
                raw_symbol: "FIRST".to_string(),
                intervals: vec![MappingInterval {
                    start_date: date!(2020 - 01 - 01),
                    end_date: date!(2030 - 01 - 01),
                    symbol: "1".to_string(),
                }],
            },
            SymbolMapping {
                raw_symbol: "SECOND".to_string(),
                intervals: vec![MappingInterval {
                    start_date: date!(2020 - 01 - 01),
                    end_date: date!(2030 - 01 - 01),
                    symbol: "2".to_string(),
                }],
            },
            SymbolMapping {
                raw_symbol: "FIRST".to_string(),
                intervals: vec![MappingInterval {
                    start_date: date!(2020 - 01 - 01),
                    end_date: date!(2030 - 01 - 01),
                    symbol: "3".to_string(),
                }],
            },
        ])
        .build();
    let def_body = encode_dbn_records(&metadata, &[first, second, latest]);

    let trade = dbn::TradeMsg {
        hd: dbn::RecordHeader::new::<dbn::TradeMsg>(dbn::rtype::MBP_0, 1, 1, ts),
        ts_recv: ts,
        price: 100_000_000_000,
        size: 5,
        action: b'T' as c_char,
        side: b'A' as c_char,
        ..Default::default()
    };

    let trade_metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Trades))
        .start(ts)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(vec![SymbolMapping {
            raw_symbol: "FIRST".to_string(),
            intervals: vec![MappingInterval {
                start_date: date!(2020 - 01 - 01),
                end_date: date!(2030 - 01 - 01),
                symbol: "1".to_string(),
            }],
        }])
        .build();
    let trade_body = encode_dbn_records(&trade_metadata, &[trade]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_dbn_responses(listener, vec![def_body, trade_body]));
    let client = historical_client_with_base_url(&base_url);
    client.set_price_precision(Symbol::from("RETAINED"), 9);
    client.set_price_precision(Symbol::from("FIRST"), 1);

    let instruments = client
        .get_range_instruments(RangeQueryParams {
            dataset: "XNAS.ITCH".to_string(),
            symbols: vec!["FIRST".to_string(), "SECOND".to_string()],
            start: ts.into(),
            end: Some((ts + 1).into()),
            limit: None,
            price_precision: None,
        })
        .await
        .unwrap();

    // Decode a follow-up trade at the earlier venue (FIRST.GLBX) to verify the
    // later definition from FIRST.XNAS replaced its precision across venues.
    let trades = client
        .get_range_trades(
            RangeQueryParams {
                dataset: "GLBX.MDP3".to_string(),
                symbols: vec!["FIRST".to_string()],
                start: ts.into(),
                end: Some((ts + 1).into()),
                limit: Some(1),
                price_precision: None,
            },
            None,
        )
        .await
        .unwrap();

    server.await.unwrap();

    assert_eq!(instruments.len(), 3);
    assert_eq!(instruments[0].id(), InstrumentId::from("FIRST.GLBX"));
    assert_eq!(instruments[2].id(), InstrumentId::from("FIRST.XNAS"));
    assert_eq!(client.price_precision(Symbol::from("RETAINED")), Some(9));
    assert_eq!(client.price_precision(Symbol::from("FIRST")), Some(7));
    assert_eq!(client.price_precision(Symbol::from("SECOND")), Some(5));
    assert_eq!(trades.len(), 1);
    assert_eq!(trades[0].instrument_id, InstrumentId::from("FIRST.GLBX"));
    assert_eq!(trades[0].price.precision, 7);
    assert_eq!(trades[0].price, Price::from("100.0000000"));
}

#[rstest]
#[tokio::test]
async fn test_price_precision_resolution_order_and_cache_miss() {
    let ts = 1_609_160_400_000_000_000_u64;

    let trade = dbn::TradeMsg {
        hd: dbn::RecordHeader::new::<dbn::TradeMsg>(dbn::rtype::MBP_0, 1, 1, ts),
        ts_recv: ts,
        price: 100_000_000_000,
        size: 5,
        action: b'T' as c_char,
        side: b'A' as c_char,
        ..Default::default()
    };

    let metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Trades))
        .start(ts)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(vec![SymbolMapping {
            raw_symbol: "ESM4".to_string(),
            intervals: vec![MappingInterval {
                start_date: date!(2020 - 12 - 28),
                end_date: date!(2020 - 12 - 29),
                symbol: "1".to_string(),
            }],
        }])
        .build();
    let body = encode_dbn_records(&metadata, &[trade]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_dbn_responses(
        listener,
        vec![body.clone(), body.clone(), body],
    ));
    let client =
        historical_client_with_base_url(&base_url).with_futures_year_digits(FuturesYearDigits::One);

    let make_params = |price_precision| RangeQueryParams {
        dataset: "GLBX.MDP3".to_string(),
        symbols: vec!["ESM4".to_string()],
        start: ts.into(),
        end: Some((ts + 1).into()),
        limit: Some(1),
        price_precision,
    };

    // Cache miss without explicit precision fails with diagnostic naming the instrument
    let err = client
        .get_range_trades(make_params(None), None)
        .await
        .expect_err("expected cache-miss error");
    let err_msg = format!("{err}");
    assert!(
        err_msg.contains("Could not resolve `price_precision`"),
        "unexpected error message: {err_msg}",
    );
    assert!(
        err_msg.contains("ESM4.GLBX"),
        "error should name the instrument: {err_msg}",
    );

    // Cached precision resolves when explicit arg is None
    client.set_price_precision(Symbol::from("ESM4"), 5);
    let cached = client
        .get_range_trades(make_params(None), None)
        .await
        .unwrap();
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].price, Price::from("100.00000"));
    assert_eq!(cached[0].price.precision, 5);

    // Explicit precision overrides cached precision
    let explicit = client
        .get_range_trades(make_params(Some(2)), None)
        .await
        .unwrap();
    server.await.unwrap();
    assert_eq!(explicit.len(), 1);
    assert_eq!(explicit[0].price, Price::from("100.00"));
    assert_eq!(explicit[0].price.precision, 2);
}

#[rstest]
#[case(1_000)]
#[case(10_000)]
#[tokio::test]
async fn test_historical_definition_batch_preserves_all_symbols(#[case] count: u32) {
    let path = test_data_path().join("test_data.definition.futures_contract.dbn.zst");
    let mut decoder = dbn::decode::dbn::Decoder::from_zstd_file(path).unwrap();
    let template = decoder
        .decode_record::<dbn::InstrumentDefMsg>()
        .unwrap()
        .unwrap()
        .clone();

    // Use 2026-12-31 (fallback year 2026 for digit '6') and 2027-01-01 (fallback year 2036)
    // so every cached maturity year (2016, 2026, 2046) differs from the cache-miss fallback.
    let prev_ts = "2026-12-31T00:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_nanosecond() as u64;
    let cur_ts = "2027-01-01T00:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_nanosecond() as u64;

    let mut prev_def = template.clone();
    prev_def.hd.instrument_id = 1;
    prev_def.ts_recv = prev_ts;
    prev_def.maturity_year = 2016;
    prev_def.expiration = "2016-09-16T00:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_nanosecond() as u64;
    prev_def.raw_symbol = str_to_cchar_array("T1U6");
    let prev_metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Definition))
        .start(prev_ts)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(vec![SymbolMapping {
            raw_symbol: "T1U6".to_string(),
            intervals: vec![MappingInterval {
                start_date: date!(2026 - 12 - 31),
                end_date: date!(2027 - 01 - 01),
                symbol: "1".to_string(),
            }],
        }])
        .build();
    let prev_def_body = encode_dbn_records(&prev_metadata, &[prev_def]);

    let mut definition = template;
    definition.ts_recv = cur_ts;
    definition.maturity_year = 2026;
    let mut definitions = Vec::with_capacity(count as usize + 2);
    let mut mappings = Vec::with_capacity(count as usize);

    for id in 1..=count {
        let raw = format!("T{id}U6");
        definition.hd.instrument_id = id;
        definition.raw_symbol = str_to_cchar_array(&raw);
        definitions.push(definition.clone());
        mappings.push(SymbolMapping {
            raw_symbol: raw,
            intervals: vec![MappingInterval {
                start_date: date!(2026 - 12 - 31),
                end_date: date!(2027 - 01 - 02),
                symbol: id.to_string(),
            }],
        });
    }

    let mut replacement = definitions[0].clone();
    replacement.maturity_year = 2046;
    definitions.push(replacement);
    let mut missing_multiplier = definitions[0].clone();
    missing_multiplier.unit_of_measure_qty = dbn::UNDEF_PRICE;
    definitions.insert(1, missing_multiplier);

    let batch_metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Definition))
        .start(cur_ts)
        .stype_in(Some(dbn::SType::Parent))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(mappings.clone())
        .build();
    let batch_def_body = encode_dbn_records(&batch_metadata, &definitions);

    let make_bbo = |instrument_id: u32, ts: u64| {
        let mut msg = dbn::BboMsg::default_for_schema(dbn::Schema::Bbo1S);
        msg.hd.publisher_id = definition.hd.publisher_id;
        msg.hd.instrument_id = instrument_id;
        msg.hd.ts_event = ts;
        msg.ts_recv = ts;
        msg.levels[0].bid_px = 100_000_000_000;
        msg.levels[0].ask_px = 101_000_000_000;
        msg.levels[0].bid_sz = 1;
        msg.levels[0].ask_sz = 1;
        msg
    };

    let mut bbo_records = Vec::with_capacity(count as usize + 1);
    bbo_records.push(make_bbo(1, prev_ts));
    for id in 1..=count {
        bbo_records.push(make_bbo(id, cur_ts));
    }

    let bbo_metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Bbo1S))
        .start(prev_ts)
        .stype_in(Some(dbn::SType::Parent))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(mappings)
        .build();
    let bbo_body = encode_dbn_records(&bbo_metadata, &bbo_records);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_dbn_responses(
        listener,
        vec![prev_def_body, batch_def_body, bbo_body],
    ));
    let client = historical_client_with_base_url(&base_url);

    let prev_instruments = client
        .get_range_instruments(RangeQueryParams {
            dataset: "GLBX.MDP3".to_string(),
            symbols: vec!["T1U6".to_string()],
            start: prev_ts.into(),
            end: Some((prev_ts + 1).into()),
            limit: None,
            price_precision: None,
        })
        .await
        .unwrap();

    assert_eq!(prev_instruments.len(), 1);
    assert_eq!(prev_instruments[0].id(), InstrumentId::from("T1U16.GLBX"));

    let instruments = client
        .get_range_instruments(RangeQueryParams {
            dataset: "GLBX.MDP3".to_string(),
            symbols: vec!["T.FUT".to_string()],
            start: cur_ts.into(),
            end: Some((cur_ts + 1).into()),
            limit: None,
            price_precision: None,
        })
        .await
        .unwrap();

    assert_eq!(instruments.len(), count as usize + 1);

    for id in 1..=count {
        let symbol = Symbol::from(format!("T{id}U26").as_str());
        assert_eq!(
            instruments[(id - 1) as usize].id(),
            InstrumentId::new(symbol, Venue::GLBX())
        );
        assert_eq!(
            instruments[(id - 1) as usize].raw_symbol(),
            Symbol::from(format!("T{id}U6").as_str())
        );
    }

    assert_eq!(
        instruments.last().unwrap().id(),
        InstrumentId::from("T1U46.GLBX")
    );

    let quotes = client
        .get_range_quotes(
            RangeQueryParams {
                dataset: "GLBX.MDP3".to_string(),
                symbols: vec!["T.FUT".to_string()],
                start: prev_ts.into(),
                end: Some((cur_ts + 1).into()),
                limit: None,
                price_precision: Some(2),
            },
            Some("bbo-1s".to_string()),
        )
        .await
        .unwrap();

    server.await.unwrap();

    assert_eq!(quotes.len(), count as usize + 1);
    assert_eq!(quotes[0].instrument_id, InstrumentId::from("T1U16.GLBX"));
    assert_eq!(quotes[1].instrument_id, InstrumentId::from("T1U46.GLBX"));

    for id in 2..=count {
        let expected = InstrumentId::new(Symbol::from(format!("T{id}U26").as_str()), Venue::GLBX());
        assert_eq!(quotes[id as usize].instrument_id, expected);
    }
}

#[rstest]
#[tokio::test]
async fn test_historical_records_use_definition_year_for_the_same_date() {
    let path = test_data_path().join("test_data.definition.futures_contract.dbn.zst");
    let mut decoder = dbn::decode::dbn::Decoder::from_zstd_file(path).unwrap();
    let mut definition = decoder
        .decode_record::<dbn::InstrumentDefMsg>()
        .unwrap()
        .unwrap()
        .clone();
    definition.ts_recv = "2028-01-01T00:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_nanosecond() as u64;
    let mappings = vec![SymbolMapping {
        raw_symbol: "ESU6".to_string(),
        intervals: vec![MappingInterval {
            start_date: date!(2028 - 01 - 01),
            end_date: date!(2028 - 01 - 02),
            symbol: definition.hd.instrument_id.to_string(),
        }],
    }];
    let def_metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Definition))
        .start(definition.ts_recv)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(mappings.clone())
        .build();
    let def_body = encode_dbn_records(&def_metadata, &[definition.clone()]);

    let mut bbo = dbn::BboMsg::default_for_schema(dbn::Schema::Bbo1S);
    bbo.hd.publisher_id = definition.hd.publisher_id;
    bbo.hd.instrument_id = definition.hd.instrument_id;
    bbo.hd.ts_event = definition.ts_recv;
    bbo.ts_recv = definition.ts_recv;
    bbo.levels[0].bid_px = 5_000_000_000_000;
    bbo.levels[0].ask_px = 5_000_250_000_000;
    bbo.levels[0].bid_sz = 10;
    bbo.levels[0].ask_sz = 12;
    let bbo_metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Bbo1S))
        .start(definition.ts_recv)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(mappings)
        .build();
    let bbo_body = encode_dbn_records(&bbo_metadata, &[bbo]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_dbn_responses(listener, vec![def_body, bbo_body]));
    let client = historical_client_with_base_url(&base_url);

    let instruments = client
        .get_range_instruments(RangeQueryParams {
            dataset: "GLBX.MDP3".to_string(),
            symbols: vec!["ESU26".to_string()],
            start: definition.ts_recv.into(),
            end: Some((definition.ts_recv + 1).into()),
            limit: Some(1),
            price_precision: None,
        })
        .await
        .unwrap();

    // Even when requesting ESU36 on the same date, the cached definition resolves ESU26.GLBX
    let quotes = client
        .get_range_quotes(
            RangeQueryParams {
                dataset: "GLBX.MDP3".to_string(),
                symbols: vec!["ESU36".to_string()],
                start: definition.ts_recv.into(),
                end: Some((definition.ts_recv + 1).into()),
                limit: Some(1),
                price_precision: None,
            },
            Some("bbo-1s".to_string()),
        )
        .await
        .unwrap();

    server.await.unwrap();

    assert_eq!(instruments.len(), 1);
    assert_eq!(instruments[0].id(), InstrumentId::from("ESU26.GLBX"));
    assert_eq!(instruments[0].raw_symbol(), Symbol::from("ESU6"));
    assert_eq!(quotes.len(), 1);
    assert_eq!(quotes[0].instrument_id, InstrumentId::from("ESU26.GLBX"));
    assert_eq!(quotes[0].bid_price, Price::from("5000.00"));
    assert_eq!(quotes[0].ask_price, Price::from("5000.25"));
}

#[rstest]
#[case(None, "SR3Z26.XCME", true)]
#[case(Some("SR3Z36.XNYM"), "SR3Z26.XCME", true)]
#[case(Some("SR3Z26.XNYM"), "SR3Z36.XCME", true)]
#[case(Some("SR3Z36.XNYM"), "SR3Z26.GLBX", false)]
#[tokio::test]
async fn test_requested_post_year_quotes_use_cached_precision_without_definitions(
    #[case] previous: Option<&str>,
    #[case] requested: &str,
    #[case] register_venue: bool,
) {
    let ts = "2027-02-01T00:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_nanosecond() as u64;
    let mut msg = dbn::BboMsg::default_for_schema(dbn::Schema::Bbo1S);
    msg.hd.publisher_id = 1;
    msg.hd.instrument_id = 42;
    msg.hd.ts_event = ts - 1;
    msg.ts_recv = ts;
    msg.levels[0].bid_px = 95_125_000_000;
    msg.levels[0].ask_px = 95_250_000_000;
    msg.levels[0].bid_sz = 7;
    msg.levels[0].ask_sz = 11;
    let metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Bbo1S))
        .start(ts)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(vec![SymbolMapping {
            raw_symbol: "SR3Z6".to_string(),
            intervals: vec![MappingInterval {
                start_date: date!(2027 - 02 - 01),
                end_date: date!(2027 - 02 - 02),
                symbol: "42".to_string(),
            }],
        }])
        .build();
    let body = encode_dbn_records(&metadata, &[msg]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());

    let server = tokio::spawn(serve_dbn_response(listener, body));
    let client = historical_client_with_base_url(&base_url);

    if let Some(previous) = previous {
        let previous = InstrumentId::from(previous);
        client.prepare_symbols_from_instrument_ids(&[previous]);
        client.set_price_precision(previous.symbol, 3);
    }

    let id = InstrumentId::from(requested);
    let symbols = if register_venue {
        client.prepare_symbols_from_instrument_ids(&[id])
    } else {
        vec![id.symbol.to_string()]
    };

    client.set_price_precision(id.symbol, 3);

    let quotes = client
        .get_range_quotes(
            RangeQueryParams {
                dataset: "GLBX.MDP3".to_string(),
                symbols,
                start: ts.into(),
                end: Some((ts + 1).into()),
                limit: Some(1),
                price_precision: None,
            },
            Some("bbo-1s".to_string()),
        )
        .await
        .unwrap();

    server.await.unwrap();

    assert_eq!(
        quotes,
        vec![QuoteTick::new(
            id,
            Price::from("95.125"),
            Price::from("95.250"),
            Quantity::from(7),
            Quantity::from(11),
            ts.into(),
            ts.into(),
        )]
    );
}
