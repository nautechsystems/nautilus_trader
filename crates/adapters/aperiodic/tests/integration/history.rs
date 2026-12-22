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

use std::{num::NonZeroUsize, sync::Arc, time::Duration};

use arrow::{
    array::{ArrayRef, Float32Array, Float64Array, Int32Array, TimestampMicrosecondArray},
    record_batch::RecordBatch,
};
use jiff::Timestamp;
use nautilus_aperiodic::{
    config::AperiodicDataClientConfig,
    data::AperiodicDataClient,
    data_types::{
        AperiodicAggregate, AperiodicDataset, AperiodicFlow, AperiodicOhlcv, AperiodicRowSource,
        AperiodicValue,
    },
    instruments::AperiodicInstrument,
    loaders::AperiodicDataLoader,
    series::{AperiodicClock, AperiodicInterval, AperiodicSeries},
};
use nautilus_common::{
    clients::DataClient,
    live::dst::{task, time},
    messages::{
        DataEvent,
        data::{DataResponse, RequestCustomData},
    },
};
use nautilus_core::{
    Params, UUID4, UnixNanos, consts::NAUTILUS_USER_AGENT, string::secret::SecretString,
};
use nautilus_model::{
    data::{CustomData, DataType, HasTsInit},
    identifiers::{ClientId, InstrumentId, Venue},
};
use nautilus_network::dst::net::{TcpListener, TcpStream};
use parquet::{
    arrow::ArrowWriter,
    basic::{Compression, ZstdLevel},
    file::properties::WriterProperties,
};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

const API_KEY: &str = "history-listing-sentinel";
const SIGNATURE: &str = "history-object-query-sentinel";
const PATH_SECRET: &str = "history-object-path-sentinel";
const EXPIRES: &str = "2099-01-01T00:00:00Z";
const EXPIRED: &str = "1970-01-01T00:00:00Z";
const JUL_OPEN: &str = "2026-07-31T23:59:00Z";
const AUG_OPEN: &str = "2026-08-01T00:00:00Z";
const AUG_CLOSE: &str = "2026-08-01T00:01:00Z";
const AUG_NEXT_CLOSE: &str = "2026-08-01T00:02:00Z";
const INSTRUMENT: AperiodicInstrument = AperiodicInstrument::BinanceBtcUsdt;
const DATASET: AperiodicDataset = AperiodicDataset::Ohlcv;
const WAIT: Duration = Duration::from_secs(5);
const CATALOG: &[u8] = include_bytes!("../../test_data/catalog.json");
const SYMBOLS: &[u8] = include_bytes!("../../test_data/symbols.json");

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_aggregate_discovery_and_description() {
    let (listener, origin) = peer(18120).await;
    let fixture = task::spawn(async move {
        let (socket, request) = read(&listener).await;
        assert_eq!(
            request.lines().next(),
            Some("GET /metadata/catalog HTTP/1.1")
        );
        respond(socket, "200 OK", "", CATALOG).await;

        let (socket, request) = read(&listener).await;
        assert_eq!(
            request.lines().next(),
            Some("GET /metadata/symbols?exchange=hyperliquid-perps HTTP/1.1"),
        );
        respond(socket, "200 OK", "", SYMBOLS).await;

        let (socket, request) = read(&listener).await;
        let target = request
            .lines()
            .next()
            .unwrap()
            .split_ascii_whitespace()
            .nth(1)
            .unwrap();
        let url = Url::parse(&format!("http://localhost{target}")).unwrap();
        assert_eq!(url.path(), "/data/impact");
        assert_eq!(
            url.query_pairs()
                .into_owned()
                .collect::<std::collections::BTreeMap<_, _>>(),
            [
                ("exchange", "hyperliquid-perps"),
                ("symbol", "perpetual-XYZ:TSLA-USDC:USDC"),
                ("interval", "30s"),
                ("timestamp", "exchange"),
                ("start_date", "2026-08-01"),
                ("end_date", "2026-08-02"),
                ("describe", "true"),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
        );
        assert!(request.to_ascii_lowercase().contains(API_KEY));
        respond(socket, "200 OK", "", br#"{
            "files":[{"year":2026,"month":8,"day":1,"url":"https://objects.example/signed-token"}],
            "expires_at":"2099-01-01T00:00:00Z",
            "row_count":15,
            "columns":{"time":"Datetime(us)","large_trade_reversal":"Float32","impact_per_notional":"Float32"},
            "sample_format":"column order",
            "sample":[["2026-08-01T00:00:00",null,0.123456789123456789]],
            "sample_note":"sample note",
            "describe_note":"describe note"
        }"#).await;
    });

    let loader = AperiodicDataLoader::new(&AperiodicDataClientConfig {
        api_key: Some(SecretString::from(API_KEY)),
        base_url_http: origin,
        ..AperiodicDataClientConfig::default()
    })
    .unwrap();

    let series = AperiodicSeries::new(
        AperiodicDataset::Impact,
        "hyperliquid-perps",
        "perpetual-XYZ:TSLA-USDC:USDC",
        AperiodicInterval::Seconds30,
        AperiodicClock::Exchange,
    )
    .unwrap();
    let catalog = loader.catalog().await.unwrap();
    let symbols = loader.symbols("hyperliquid-perps").await.unwrap();
    let listing = loader
        .describe(
            &series,
            "2026-08-01".parse().unwrap(),
            "2026-08-02".parse().unwrap(),
        )
        .await
        .unwrap();
    fixture.await.unwrap();

    assert_eq!(catalog, serde_json::from_slice::<Value>(CATALOG).unwrap());
    assert_eq!(symbols, serde_json::from_slice::<Value>(SYMBOLS).unwrap());
    assert_eq!(listing.files, [(2026, 8, Some(1))]);
    assert_eq!(listing.expires_at, EXPIRES.parse::<Timestamp>().unwrap());
    assert_eq!(listing.row_count, Some(15));
    assert_eq!(
        listing.columns.unwrap().get(),
        r#"{"time":"Datetime(us)","large_trade_reversal":"Float32","impact_per_notional":"Float32"}"#
    );
    assert_eq!(listing.sample_format.as_deref(), Some("column order"));
    let sample = listing.sample.unwrap();
    assert_eq!(
        sample[0]
            .iter()
            .map(|value| value.get())
            .collect::<Vec<_>>(),
        [r#""2026-08-01T00:00:00""#, "null", "0.123456789123456789"]
    );
    assert_eq!(listing.sample_note.as_deref(), Some("sample note"));
    assert_eq!(listing.describe_note.as_deref(), Some("describe note"));
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_aggregate_history_separates_archive_from_replay() {
    let (listing, listing_url) = peer(18121).await;
    let (objects, object_url) = peer(18122).await;
    let open = nanos("2026-08-01T00:00:15Z");
    let close = nanos("2026-08-01T00:00:30Z");
    let open_us = i64::try_from(open.as_u64() / 1_000).unwrap();
    let batch = RecordBatch::try_from_iter([
        (
            "time",
            Arc::new(TimestampMicrosecondArray::from(vec![
                open_us - 15_000_000,
                open_us,
            ])) as ArrayRef,
        ),
        (
            "amihud_like",
            Arc::new(Float32Array::from(vec![9.5, 0.125])),
        ),
        (
            "kyle_like_lambda",
            Arc::new(Float32Array::from(vec![Some(8.0), None])),
        ),
        (
            "impact_per_notional",
            Arc::new(Float32Array::from(vec![7.0, -0.25])),
        ),
        (
            "large_trade_reversal",
            Arc::new(Float32Array::from(vec![6.0, 0.5])),
        ),
        (
            "directional_impact_asymmetry",
            Arc::new(Float32Array::from(vec![5.0, 1.0])),
        ),
    ])
    .unwrap();
    let mut writer = ArrowWriter::try_new(Vec::new(), batch.schema(), None).unwrap();
    writer.write(&batch).unwrap();
    let bytes = writer.into_inner().unwrap();

    let served = task::spawn(async move {
        for _ in 0..2 {
            let (socket, request) = read(&listing).await;
            let target = request
                .lines()
                .next()
                .unwrap()
                .split_ascii_whitespace()
                .nth(1)
                .unwrap();
            let url = Url::parse(&format!("http://localhost{target}")).unwrap();
            assert_eq!(url.path(), "/data/impact");
            let params = url
                .query_pairs()
                .into_owned()
                .collect::<std::collections::BTreeMap<_, _>>();
            assert_eq!(params["exchange"], "okx-perps");
            assert_eq!(params["symbol"], "perpetual-TSLA-USDT:USDT");
            assert_eq!(params["timestamp"], "exchange");
            assert_eq!(params["interval"], "15s");
            assert_eq!(params["start_date"], "2026-08-01");
            assert_eq!(params["end_date"], "2026-08-01");
            respond_listing(socket, json!([file(&object_url, Some(1), "aug")]), EXPIRES).await;
            let (socket, request) = read(&objects).await;
            assert_object(&request, "aug");
            respond(socket, "200 OK", "", &bytes).await;
        }
    });

    let loader = AperiodicDataLoader::new(&AperiodicDataClientConfig {
        api_key: Some(SecretString::from(API_KEY)),
        base_url_http: listing_url,
        ..AperiodicDataClientConfig::default()
    })
    .unwrap();

    let series = AperiodicSeries::new(
        AperiodicDataset::Impact,
        "okx-perps",
        "perpetual-TSLA-USDT:USDT",
        AperiodicInterval::Seconds15,
        AperiodicClock::Exchange,
    )
    .unwrap();
    let rows = loader
        .request_series(&series, close, close, None)
        .await
        .unwrap();
    let archive = loader
        .request_archive_fields(&series, close, close)
        .await
        .unwrap();
    served.await.unwrap();

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].data_type, series.data_type());
    let row = rows[0]
        .data
        .as_any()
        .downcast_ref::<AperiodicAggregate>()
        .unwrap();
    assert_eq!(row.ts_open, open);
    assert_eq!(row.ts_event, close);
    assert_eq!(row.ts_init, close);
    assert_eq!(
        row.fields,
        [
            ("amihud_like".into(), Some(AperiodicValue::Float(0.125))),
            ("kyle_like_lambda".into(), None),
            (
                "impact_per_notional".into(),
                Some(AperiodicValue::Float(-0.25))
            ),
            (
                "directional_impact_asymmetry".into(),
                Some(AperiodicValue::Float(1.0))
            ),
        ]
        .into()
    );
    assert_eq!(archive.len(), 1);
    assert_eq!(archive[0].ts_event, close);
    assert_eq!(
        archive[0].fields,
        [(
            "large_trade_reversal".into(),
            Some(AperiodicValue::Float(0.5))
        ),]
        .into()
    );
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_history_preserves_identity_filters_and_correlation() {
    let (listing, listing_url) = peer(18081).await;
    let (objects, object_url) = peer(18082).await;

    let served = task::spawn(async move {
        let request = read(&listing).await;
        assert_listing(&request.1, "ohlcv", "2026-07-31", "2026-08-01");
        let files = json!([
            file(&object_url, Some(1), "aug"),
            file(&object_url, None, "jul"),
            {"year": 2026, "month": 8, "day": 2, "url": "invalid"},
        ]);
        respond_listing(request.0, files, EXPIRES).await;

        let request = read(&objects).await;
        assert_object(&request.1, "jul");
        let july = candle_file(&[
            (JUL_OPEN, 101.1),
            ("2026-07-01T00:00:00Z", 99.1),
            (JUL_OPEN, 101.1),
        ]);
        respond(request.0, "200 OK", "", &july).await;

        let request = read(&objects).await;
        assert_object(&request.1, "aug");
        let august = candle_file(&[
            (AUG_CLOSE, 103.1),
            (AUG_NEXT_CLOSE, 104.1),
            (AUG_OPEN, 102.1),
        ]);
        respond(request.0, "200 OK", "", &august).await;
    });

    let (mut client, mut events) = connected_client(&listing_url).await;
    let mut request = history_request();
    let params = Params::new([("caller".into(), json!("history"))].into());
    request.params = Some(params.clone());
    request.end = Some(nanos(AUG_NEXT_CLOSE).to_datetime_utc());
    client.request_data(request.clone()).unwrap();

    let DataEvent::Response(DataResponse::Data(response)) = next_event(&mut events).await else {
        panic!("expected historical custom data response");
    };

    let rows = response.data.downcast_ref::<Vec<CustomData>>().unwrap();
    let expected_type = DATASET.data_type(INSTRUMENT);
    assert_eq!(response.correlation_id, request.request_id);
    assert_eq!(response.client_id, request.client_id);
    assert_eq!(response.venue, Some(Venue::from("BINANCE")));
    assert_eq!(response.data_type, expected_type);
    assert_eq!(response.start, Some(nanos(AUG_OPEN)));
    assert_eq!(response.end, Some(nanos(AUG_NEXT_CLOSE)));
    assert_eq!(response.params, Some(params));
    assert_eq!(rows.len(), 3);

    let expected_rows = [
        (AUG_OPEN, "101.1"),
        (AUG_CLOSE, "102.1"),
        (AUG_NEXT_CLOSE, "103.1"),
    ];

    for (row, (close, price)) in rows.iter().zip(expected_rows) {
        let price = Decimal::from_str_exact(price).unwrap();
        assert_eq!(row.data_type, expected_type);
        assert_eq!(row.data_type.identifier(), Some("BTCUSDT-PERP.BINANCE"));
        assert_eq!(
            serde_json::to_value(row.data_type.metadata()).unwrap(),
            json!({"interval": "1m", "timestamp_type": "true"}),
        );
        assert_eq!(row.ts_init(), nanos(close));
        assert_eq!(
            row.data.as_any().downcast_ref::<AperiodicOhlcv>(),
            Some(&AperiodicOhlcv {
                instrument_id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
                open: price,
                high: price + Decimal::ONE,
                low: price - Decimal::ONE,
                close: price + Decimal::TWO,
                volume: Decimal::from_str_exact("40000.00390625").unwrap(),
                volume_notional: Decimal::from_str_exact("1000000.0625").unwrap(),
                ts_event: nanos(close),
                ts_init: nanos(close),
                source: AperiodicRowSource::History,
            }),
        );
    }

    finish(served).await;
    client.disconnect().await.unwrap();
    assert!(events.try_recv().is_err());
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_flow_history_wraps_nullable_flow() {
    let (listing, listing_url) = peer(18081).await;
    let (objects, object_url) = peer(18082).await;

    let served = task::spawn(async move {
        let request = read(&listing).await;
        assert_listing(&request.1, "flow", "2026-08-01", "2026-08-01");
        respond_listing(
            request.0,
            json!([file(&object_url, Some(1), "flow")]),
            EXPIRES,
        )
        .await;

        let request = read(&objects).await;
        assert_object(&request.1, "flow");
        respond(request.0, "200 OK", "", &flow_file()).await;
    });

    let (mut client, mut events) = connected_client(&listing_url).await;
    let mut request = history_request();
    request.start = request.end;
    request.data_type = AperiodicDataset::Flow.data_type(INSTRUMENT);
    client.request_data(request.clone()).unwrap();

    let DataEvent::Response(DataResponse::Data(response)) = next_event(&mut events).await else {
        panic!("expected historical flow response");
    };

    let rows = response.data.downcast_ref::<Vec<CustomData>>().unwrap();

    let [row] = rows.as_slice() else {
        panic!("expected one flow row");
    };

    let flow = row.data.as_any().downcast_ref::<AperiodicFlow>().unwrap();

    assert_eq!(response.correlation_id, request.request_id);
    assert_eq!(response.data_type, request.data_type);
    assert_eq!(row.data_type, request.data_type);
    assert_eq!(flow.instrument_id, INSTRUMENT.instrument_id());
    assert_eq!(flow.ts_event, nanos(AUG_CLOSE));
    assert_eq!(flow.ts_init, nanos(AUG_CLOSE));
    assert_eq!(flow.taker_buy_count, 7);
    assert_eq!(
        flow.taker_buy_volume,
        Decimal::from_str_exact("1000000.0625").unwrap()
    );
    assert_eq!(flow.flow_toxicity_score, None);
    finish(served).await;
    client.disconnect().await.unwrap();
    assert!(events.try_recv().is_err());
}

#[rstest]
#[case::empty(None, None)]
#[case::success(Some(("200 OK", false)), None)]
#[case::failure(Some(("403 Forbidden", false)), Some("HTTP 403"))]
#[case::partial(Some(("206 Partial Content", false)), Some("HTTP 206"))]
#[case::retry_after_deadline(Some(("429 Too Many Requests", false)), Some("HTTP 429"))]
#[case::wrong_schema(
    Some(("200 OK", true)),
    Some("Invalid or missing Aperiodic Parquet field open")
)]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_history_row_limit_requires_complete_retrieval(
    #[case] final_file: Option<(&'static str, bool)>,
    #[case] expected_error: Option<&'static str>,
) {
    let (listing, listing_url) = peer(18081).await;
    let (objects, object_url) = peer(18082).await;

    let served = task::spawn(async move {
        let request = read(&listing).await;
        assert_listing(&request.1, "ohlcv", "2026-07-31", "2026-08-01");

        let files = final_file.map_or_else(
            || json!([]),
            |_| {
                json!([
                    file(&object_url, None, "jul"),
                    file(&object_url, Some(1), "aug")
                ])
            },
        );

        respond_listing(request.0, files, EXPIRES).await;

        if let Some((status, wrong_schema)) = final_file {
            let request = read(&objects).await;
            assert_object(&request.1, "jul");
            respond(request.0, "200 OK", "", &candle_file(&[(JUL_OPEN, 101.1)])).await;
            let request = read(&objects).await;
            assert_object(&request.1, "aug");

            let body = if wrong_schema {
                let open = AUG_OPEN.parse::<Timestamp>().unwrap().as_microsecond();
                let time = Arc::new(TimestampMicrosecondArray::from(vec![open])) as ArrayRef;
                parquet_file(&RecordBatch::try_from_iter([("time", time)]).unwrap())
            } else if status != "200 OK" {
                format!("{object_url}/{PATH_SECRET}?sig={SIGNATURE} {API_KEY}").into_bytes()
            } else {
                candle_file(&[(AUG_OPEN, 102.1)])
            };

            respond(request.0, status, "retry-after: 36000\r\n", &body).await;
        }
    });

    if let Some(expected_error) = expected_error {
        let (mut client, mut events) = connected_client(&listing_url).await;
        let mut request = history_request();
        request.limit = NonZeroUsize::new(1);
        client.request_data(request.clone()).unwrap();

        let DataEvent::RequestFailed(failure) = next_event(&mut events).await else {
            panic!("expected historical request failure");
        };

        assert_eq!(failure.request_id, request.request_id);
        assert!(failure.reason.contains(expected_error));
        assert!(failure.response.is_none());
        assert_redacted(&format!("{failure:?}"));
        client.disconnect().await.unwrap();
    } else {
        let loader = AperiodicDataLoader::new(&config(&listing_url)).unwrap();
        let rows = time::timeout(
            WAIT,
            loader.request_history(
                DATASET,
                INSTRUMENT,
                nanos(AUG_OPEN),
                nanos(AUG_CLOSE),
                NonZeroUsize::new(1),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let clocks: Vec<_> = rows.iter().map(HasTsInit::ts_init).collect();

        let expected = if final_file.is_some() {
            vec![nanos(AUG_OPEN)]
        } else {
            Vec::new()
        };

        assert_eq!(clocks, expected);
    }

    finish(served).await;
}

#[rstest]
#[case::redirect("302 Found", "HTTP request failed or redirect was rejected")]
#[case::denied(
    "403 Forbidden",
    "HTTP 403, the API key's plan may not include this dataset, symbol, interval, or date range"
)]
#[case::partial("206 Partial Content", "HTTP 206")]
#[case::retry_after_deadline("429 Too Many Requests", "HTTP 429")]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_authenticated_listing_stops_at_access_failure(
    #[case] status: &'static str,
    #[case] expected: &str,
) {
    let (listing, listing_url) = peer(18081).await;
    let (untrusted, untrusted_url) = peer(18082).await;

    let served = task::spawn(async move {
        let request = read(&listing).await;
        assert_listing(&request.1, "flow", "2026-07-31", "2026-07-31");
        let headers = format!(
            "location: {untrusted_url}/{PATH_SECRET}?sig={SIGNATURE}\r\nretry-after: 36000\r\n"
        );
        let body = json!({"files": [], "expires_at": EXPIRES, "secret": API_KEY}).to_string();
        respond(request.0, status, &headers, body.as_bytes()).await;
        listing
    });

    let loader = AperiodicDataLoader::new(&config(&listing_url)).unwrap();
    assert_redacted(&format!("{loader:?}"));
    let error = time::timeout(
        WAIT,
        loader.request_history(
            AperiodicDataset::Flow,
            INSTRUMENT,
            nanos(AUG_OPEN),
            nanos(AUG_OPEN),
            None,
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        error.to_string().contains(expected)
            || (status == "302 Found" && error.to_string().contains("HTTP 302"))
    );
    assert_redacted(&format!("{error:#} {error:?}"));
    let listing = time::timeout(WAIT, served).await.unwrap().unwrap();
    let observation = Duration::from_millis(25);
    assert!(
        time::timeout(observation, untrusted.accept())
            .await
            .is_err()
    );
    assert!(time::timeout(observation, listing.accept()).await.is_err());
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_history_rejects_oversized_listing_before_full_body() {
    let (listing, listing_url) = peer(18081).await;
    let server = task::spawn(async move {
        let (mut stream, request) = read(&listing).await;
        assert_listing(&request, "ohlcv", "2026-07-31", "2026-07-31");
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1048578\r\nconnection: close\r\n\r\n")
            .await;
        let _ = stream.write_all(&vec![b'x'; 1_048_577]).await;
        let _ = stream.flush().await;
        stream
    });

    let loader = AperiodicDataLoader::new(&config(&listing_url)).unwrap();
    let result = time::timeout(
        WAIT,
        loader.request_history(DATASET, INSTRUMENT, nanos(AUG_OPEN), nanos(AUG_OPEN), None),
    )
    .await;
    let _stream = time::timeout(WAIT, server).await.unwrap().unwrap();

    assert_eq!(
        result.unwrap().unwrap_err().to_string(),
        "Aperiodic history HTTP request failed or redirect was rejected",
    );
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_history_rejects_oversized_object() {
    let (listing, listing_url) = peer(18081).await;
    let (objects, object_url) = peer(18082).await;

    let served = task::spawn(async move {
        let (stream, request) = read(&listing).await;
        assert_listing(&request, "ohlcv", "2026-07-31", "2026-07-31");
        respond_listing(
            stream,
            json!([file(&object_url, None, "oversized")]),
            EXPIRES,
        )
        .await;

        let (mut stream, request) = read(&objects).await;
        assert_object(&request, "oversized");
        let body = vec![0; 16 * 1024 * 1024 + 1];
        let response = response_bytes("200 OK", "", &body);
        let _ = stream.write_all(&response).await;
        let _ = stream.flush().await;
        stream
    });

    let loader = AperiodicDataLoader::new(&config(&listing_url)).unwrap();
    let error = time::timeout(
        WAIT,
        loader.request_history(DATASET, INSTRUMENT, nanos(AUG_OPEN), nanos(AUG_OPEN), None),
    )
    .await
    .unwrap()
    .unwrap_err();
    let _stream = time::timeout(WAIT, served).await.unwrap().unwrap();

    assert_eq!(
        error.root_cause().to_string(),
        "Aperiodic history response exceeds the byte limit",
    );
}

#[rstest]
#[case::success(EXPIRES, true, None)]
#[case::missing_partition(EXPIRES, false, Some("coverage changed"))]
#[case::expires_again(EXPIRED, true, Some("expired again"))]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_expired_listing_refreshes_once(
    #[case] refreshed_expiry: &'static str,
    #[case] keep_partition: bool,
    #[case] expected_error: Option<&'static str>,
) {
    let (listing, listing_url) = peer(18081).await;
    let (objects, object_url) = peer(18082).await;

    let served = task::spawn(async move {
        let request = read(&listing).await;
        assert_listing(&request.1, "ohlcv", "2026-07-31", "2026-07-31");
        respond_listing(
            request.0,
            json!([file(&object_url, None, "stale")]),
            EXPIRED,
        )
        .await;
        let request = read(&listing).await;
        assert_listing(&request.1, "ohlcv", "2026-07-31", "2026-07-31");

        let files = if keep_partition {
            json!([file(&object_url, None, "fresh")])
        } else {
            json!([])
        };

        respond_listing(request.0, files, refreshed_expiry).await;

        if expected_error.is_none() {
            let request = read(&objects).await;
            assert_object(&request.1, "fresh");
            respond(request.0, "200 OK", "", &candle_file(&[(JUL_OPEN, 101.1)])).await;
        }

        listing
    });

    let loader = AperiodicDataLoader::new(&config(&listing_url)).unwrap();
    let result = time::timeout(
        WAIT,
        loader.request_history(DATASET, INSTRUMENT, nanos(AUG_OPEN), nanos(AUG_OPEN), None),
    )
    .await
    .unwrap();

    if let Some(expected_error) = expected_error {
        assert!(result.unwrap_err().to_string().contains(expected_error));
    } else {
        assert_eq!(
            result
                .unwrap()
                .iter()
                .map(HasTsInit::ts_init)
                .collect::<Vec<_>>(),
            vec![nanos(AUG_OPEN)],
        );
    }

    let listing = time::timeout(WAIT, served).await.unwrap().unwrap();
    assert!(
        time::timeout(Duration::from_millis(25), listing.accept())
            .await
            .is_err()
    );
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_disconnect_settles_history_and_discards_late_completion() {
    let (listing, listing_url) = peer(18081).await;
    let (objects, object_url) = peer(18082).await;
    let (held, seen) = tokio::sync::oneshot::channel();
    let (release, late) = tokio::sync::oneshot::channel();

    let served = task::spawn(async move {
        let request = read(&listing).await;
        respond_listing(request.0, json!([file(&object_url, None, "held")]), EXPIRES).await;
        let (mut stream, request) = read(&objects).await;
        assert_object(&request, "held");
        held.send(()).unwrap();
        late.await.unwrap();
        let body = candle_file(&[(JUL_OPEN, 101.1)]);
        let _ = stream.write_all(&response_bytes("200 OK", "", &body)).await;
        let _ = stream.shutdown().await;

        let request = read(&listing).await;
        respond_listing(request.0, json!([]), EXPIRES).await;
    });

    let (mut client, mut events) = connected_client(&listing_url).await;
    let request = history_request();
    client.request_data(request.clone()).unwrap();
    time::timeout(WAIT, seen).await.unwrap().unwrap();
    assert!(
        client
            .request_data(request.clone())
            .unwrap_err()
            .to_string()
            .contains("Duplicate"),
    );

    client.disconnect().await.unwrap();

    let DataEvent::RequestFailed(failure) = next_event(&mut events).await else {
        panic!("expected cancellation");
    };

    assert_eq!(failure.request_id, request.request_id);
    assert_eq!(failure.reason, "Aperiodic client disconnected");
    assert!(failure.response.is_none());

    client.connect().await.unwrap();
    release.send(()).unwrap();
    client.request_data(request.clone()).unwrap();

    let DataEvent::Response(DataResponse::Data(response)) = next_event(&mut events).await else {
        panic!("expected the replacement request to complete");
    };

    assert_eq!(response.correlation_id, request.request_id);
    assert!(
        response
            .data
            .downcast_ref::<Vec<CustomData>>()
            .unwrap()
            .is_empty()
    );
    finish(served).await;
    client.disconnect().await.unwrap();
    assert!(events.try_recv().is_err());
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_history_validates_before_transport() {
    let (listing, listing_url) = peer(18081).await;
    let (mut client, mut events) = connected_client(&listing_url).await;
    let valid = history_request();
    let mut missing = valid.clone();
    missing.start = None;
    let mut reversed = valid.clone();
    reversed.end = Some(nanos(JUL_OPEN).to_datetime_utc());
    let mut wide = valid.clone();
    wide.end = Some("2026-10-01T00:00:00Z".parse().unwrap());
    let mut wrong_clock = valid.clone();

    let clock = Params::new(
        [
            ("interval".into(), json!("1m")),
            ("timestamp_type".into(), json!(true)),
        ]
        .into(),
    );

    wrong_clock.data_type = DataType::new(
        "AperiodicOhlcv",
        Some(clock),
        Some("BTCUSDT-PERP.BINANCE".into()),
    );

    let mut wrong_instrument = valid.clone();
    wrong_instrument.data_type =
        DataType::new("AperiodicOhlcv", None, Some("ETHUSDT-PERP.BINANCE".into()));
    let mut wrong_topic = valid;
    let mut data_type = serde_json::to_value(&wrong_topic.data_type).unwrap();
    data_type["topic"] = json!("different.topic");
    wrong_topic.data_type = serde_json::from_value(data_type).unwrap();

    for (request, reason) in [
        (missing, "requires start and end"),
        (reversed, "start exceeds end"),
        (wide, "range exceeds 31 days"),
        (wrong_clock, "timestamp_type=true metadata"),
        (wrong_instrument, "Unsupported Aperiodic instrument ID"),
        (wrong_topic, "Invalid Aperiodic history data topic"),
    ] {
        assert!(
            client
                .request_data(request)
                .unwrap_err()
                .to_string()
                .contains(reason)
        );
    }

    client.disconnect().await.unwrap();
    assert!(events.try_recv().is_err());
    assert!(
        time::timeout(Duration::from_millis(25), listing.accept())
            .await
            .is_err()
    );
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_object_denied_after_expiry_refreshes_listing() {
    use nautilus_core::time::wall_clock_now;

    let (listing, listing_url) = peer(18081).await;
    let (objects, object_url) = peer(18082).await;

    let served = task::spawn(async move {
        let (stream, request) = read(&listing).await;
        assert_listing(&request, "ohlcv", "2026-07-31", "2026-07-31");
        let lifetime = Duration::from_secs(1);
        let expiry = Timestamp::try_from(wall_clock_now() + lifetime).unwrap();
        let reply_at = time::Instant::now() + lifetime;
        respond_listing(
            stream,
            json!([file(&object_url, None, "stale")]),
            &expiry.to_string(),
        )
        .await;

        let (stream, request) = read(&objects).await;
        assert_object(&request, "stale");
        time::sleep_until(reply_at).await;
        respond(stream, "403 Forbidden", "", b"").await;

        let (stream, request) = read(&listing).await;
        assert_listing(&request, "ohlcv", "2026-07-31", "2026-07-31");
        respond_listing(stream, json!([file(&object_url, None, "fresh")]), EXPIRES).await;

        let (stream, request) = read(&objects).await;
        assert_object(&request, "fresh");
        respond(stream, "200 OK", "", &candle_file(&[(JUL_OPEN, 101.1)])).await;
    });

    let loader = AperiodicDataLoader::new(&config(&listing_url)).unwrap();
    let rows = time::timeout(
        WAIT,
        loader.request_history(DATASET, INSTRUMENT, nanos(AUG_OPEN), nanos(AUG_OPEN), None),
    )
    .await
    .unwrap()
    .unwrap();
    finish(served).await;

    assert_eq!(
        rows.iter().map(HasTsInit::ts_init).collect::<Vec<_>>(),
        vec![nanos(AUG_OPEN)],
    );
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_object_retry_refreshes_expired_signature_before_send() {
    use nautilus_core::time::wall_clock_now;

    let (listing, listing_url) = peer(18081).await;
    let (objects, object_url) = peer(18082).await;

    let served = task::spawn(async move {
        let request = read(&listing).await;
        let expiry = Timestamp::try_from(wall_clock_now() + Duration::from_secs(1)).unwrap();
        respond_listing(
            request.0,
            json!([file(&object_url, None, "stale")]),
            &expiry.to_string(),
        )
        .await;

        let request = read(&objects).await;
        assert_object(&request.1, "stale");
        respond(
            request.0,
            "503 Service Unavailable",
            "retry-after: 2\r\n",
            b"",
        )
        .await;

        let request = read(&listing).await;
        respond_listing(
            request.0,
            json!([file(&object_url, None, "fresh")]),
            EXPIRES,
        )
        .await;

        let request = read(&objects).await;
        assert_object(&request.1, "fresh");
        respond(request.0, "200 OK", "", &candle_file(&[(JUL_OPEN, 101.1)])).await;
    });

    let loader = AperiodicDataLoader::new(&config(&listing_url)).unwrap();
    let rows = time::timeout(
        WAIT,
        loader.request_history(DATASET, INSTRUMENT, nanos(AUG_OPEN), nanos(AUG_OPEN), None),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(
        rows.iter().map(HasTsInit::ts_init).collect::<Vec<_>>(),
        vec![nanos(AUG_OPEN)]
    );
    finish(served).await;
}

#[cfg(all(feature = "simulation", madsim))]
#[rstest]
#[case::after_deadline(10)]
#[case::outside_clock_range(u64::MAX)]
#[madsim::test]
async fn test_refresh_shares_original_deadline(#[case] retry_after_secs: u64) {
    let (listing, listing_url) = peer(18081).await;
    let served = task::spawn(async move {
        let request = read(&listing).await;
        respond(
            request.0,
            "429 Too Many Requests",
            "retry-after: 55\r\n",
            b"",
        )
        .await;
        let request = read(&listing).await;
        respond_listing(
            request.0,
            json!([file("http://127.0.0.1:18082", None, "stale")]),
            EXPIRED,
        )
        .await;
        let request = read(&listing).await;
        respond(
            request.0,
            "429 Too Many Requests",
            &format!("retry-after: {retry_after_secs}\r\n"),
            b"",
        )
        .await;
        listing
    });

    let loader = AperiodicDataLoader::new(&config(&listing_url)).unwrap();
    let result = loader
        .request_history(DATASET, INSTRUMENT, nanos(AUG_OPEN), nanos(AUG_OPEN), None)
        .await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Aperiodic history returned HTTP 429"
    );
    let listing = time::timeout(WAIT, served).await.unwrap().unwrap();
    assert!(time::timeout(WAIT, listing.accept()).await.is_err());
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_stalled_retry_stops_at_original_deadline() {
    let (listing, listing_url) = peer(18081).await;
    let served = task::spawn(async move {
        let request = read(&listing).await;
        respond(
            request.0,
            "429 Too Many Requests",
            "retry-after: 55\r\n",
            b"",
        )
        .await;
        let stalled = read(&listing).await;
        (listing, stalled.0)
    });

    let loader = AperiodicDataLoader::new(&config(&listing_url)).unwrap();
    let started = time::Instant::now();
    let result = loader
        .request_history(DATASET, INSTRUMENT, nanos(AUG_OPEN), nanos(AUG_OPEN), None)
        .await;
    let elapsed = started.elapsed();
    let (listing, _stalled) = time::timeout(WAIT, served).await.unwrap().unwrap();

    assert_eq!(
        result.unwrap_err().to_string(),
        "Aperiodic history deadline elapsed"
    );
    assert_eq!(elapsed.as_secs(), 60);
    assert!(time::timeout(WAIT, listing.accept()).await.is_err());
}

fn config(listing_url: &str) -> AperiodicDataClientConfig {
    AperiodicDataClientConfig::builder()
        .api_key(SecretString::from(API_KEY))
        .base_url_http(format!("{listing_url}/api/v1"))
        .publish_instrument(false)
        .build()
}

async fn connected_client(
    listing_url: &str,
) -> (
    AperiodicDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut client = AperiodicDataClient::new(
        ClientId::from("APERIODIC"),
        config(listing_url),
        sender.into(),
    )
    .unwrap();
    client.connect().await.unwrap();
    (client, receiver)
}

fn history_request() -> RequestCustomData {
    RequestCustomData::new(
        ClientId::from("APERIODIC"),
        DATASET.data_type(INSTRUMENT),
        Some(nanos(AUG_OPEN).to_datetime_utc()),
        Some(nanos(AUG_CLOSE).to_datetime_utc()),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

fn nanos(timestamp: &str) -> UnixNanos {
    timestamp.parse().unwrap()
}

async fn next_event(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> DataEvent {
    time::timeout(WAIT, receiver.recv()).await.unwrap().unwrap()
}

async fn finish(task: task::JoinHandle<()>) {
    time::timeout(WAIT, task).await.unwrap().unwrap();
}

pub(super) async fn peer(port: u16) -> (TcpListener, String) {
    let address = if cfg!(all(feature = "simulation", madsim)) {
        format!("127.0.0.1:{port}")
    } else {
        "127.0.0.1:0".to_string()
    };

    let listener = TcpListener::bind(address.as_str()).await.unwrap();
    #[cfg(not(all(feature = "simulation", madsim)))]
    let address = listener.local_addr().unwrap();
    (listener, format!("http://{address}"))
}

pub(super) async fn read(listener: &TcpListener) -> (TcpStream, String) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut buffer = Vec::new();
    while !buffer.ends_with(b"\r\n\r\n") {
        buffer.push(stream.read_u8().await.unwrap());
    }

    let request = String::from_utf8(buffer).unwrap();
    assert_eq!(
        request
            .lines()
            .find_map(|line| line.strip_prefix("user-agent: ")),
        Some(NAUTILUS_USER_AGENT),
    );
    (stream, request)
}

fn response_bytes(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n{headers}\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

pub(super) async fn respond(mut stream: TcpStream, status: &str, headers: &str, body: &[u8]) {
    stream
        .write_all(&response_bytes(status, headers, body))
        .await
        .unwrap();
    stream.shutdown().await.unwrap();
}

pub(super) async fn respond_listing(stream: TcpStream, files: Value, expires_at: &str) {
    let body = json!({"files": files, "expires_at": expires_at}).to_string();
    respond(
        stream,
        "200 OK",
        "content-type: application/json\r\n",
        body.as_bytes(),
    )
    .await;
}

fn file(origin: &str, day: Option<u8>, tag: &str) -> Value {
    let url = format!("{origin}/{PATH_SECRET}/{tag}?sig={SIGNATURE}");

    match day {
        Some(day) => json!({"year": 2026, "month": 8, "day": day, "url": url}),
        None => json!({"year": 2026, "month": 7, "url": url}),
    }
}

fn assert_listing(request: &str, dataset: &str, start: &str, end: &str) {
    let mut parts = request.lines().next().unwrap().split_whitespace();
    assert_eq!(parts.next(), Some("GET"));
    let target = parts.next().unwrap();
    assert_eq!(parts.next(), Some("HTTP/1.1"));
    let url = Url::parse(&format!("http://localhost{target}")).unwrap();
    assert_eq!(url.path(), format!("/api/v1/data/{dataset}"));
    let mut query: Vec<_> = url
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    query.sort_unstable();
    assert_eq!(
        query,
        [
            ("end_date", end),
            ("exchange", "binance-futures"),
            ("interval", "1m"),
            ("start_date", start),
            ("symbol", "perpetual-BTC-USDT:USDT"),
            ("timestamp", "true"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string())),
    );
    assert!(
        request
            .lines()
            .any(|line| line == format!("x-api-key: {API_KEY}"))
    );
    assert!(!request.contains(SIGNATURE));
}

fn assert_object(request: &str, tag: &str) {
    assert_eq!(
        request.lines().next().unwrap(),
        format!("GET /{PATH_SECRET}/{tag}?sig={SIGNATURE} HTTP/1.1"),
    );
    assert!(!request.to_ascii_lowercase().contains("x-api-key"));
    assert!(!request.to_ascii_lowercase().contains("authorization:"));
    assert!(!request.contains(API_KEY));
}

fn assert_redacted(diagnostics: &str) {
    for secret in [API_KEY, PATH_SECRET, SIGNATURE] {
        assert!(!diagnostics.contains(secret));
    }
}

pub(super) fn candle_file(rows: &[(&str, f64)]) -> Vec<u8> {
    let time: Vec<_> = rows
        .iter()
        .map(|(open, _)| open.parse::<Timestamp>().unwrap().as_microsecond())
        .collect();
    let prices =
        |offset| Float64Array::from_iter_values(rows.iter().map(|(_, price)| price + offset));
    let batch = RecordBatch::try_from_iter([
        ("time", Arc::new(TimestampMicrosecondArray::from(time)) as _),
        ("open", Arc::new(prices(0.0)) as _),
        ("high", Arc::new(prices(1.0)) as _),
        ("low", Arc::new(prices(-1.0)) as _),
        ("close", Arc::new(prices(2.0)) as _),
        (
            "volume",
            Arc::new(Float32Array::from(vec![40_000.004; rows.len()])) as _,
        ),
        (
            "volume_notional",
            Arc::new(Float32Array::from(vec![1_000_000.06; rows.len()])) as _,
        ),
    ])
    .unwrap();
    parquet_file(&batch)
}

fn flow_file() -> Vec<u8> {
    let schema: Value =
        serde_json::from_str(include_str!("../../test_data/parquet_schema.json")).unwrap();

    let fields = schema["flow"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, kind)| {
            let column: ArrayRef = match kind.as_str().unwrap() {
                "timestamp[us]" => {
                    let open = AUG_OPEN.parse::<Timestamp>().unwrap().as_microsecond();
                    Arc::new(TimestampMicrosecondArray::from(vec![open]))
                }
                "int32" => Arc::new(Int32Array::from(vec![7])),
                "float32" if name == "flow_toxicity_score" => {
                    Arc::new(Float32Array::from(vec![None]))
                }
                "float32" if name == "taker_buy_volume" => {
                    Arc::new(Float32Array::from(vec![1_000_000.06]))
                }
                "float32" => Arc::new(Float32Array::from(vec![0.25])),
                kind => panic!("unexpected flow field type {kind}"),
            };

            (name.as_str(), column)
        });

    parquet_file(&RecordBatch::try_from_iter(fields).unwrap())
}

fn parquet_file(batch: &RecordBatch) -> Vec<u8> {
    let properties = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::default()))
        .build();
    let mut writer = ArrowWriter::try_new(Vec::new(), batch.schema(), Some(properties)).unwrap();
    writer.write(batch).unwrap();
    writer.into_inner().unwrap()
}
