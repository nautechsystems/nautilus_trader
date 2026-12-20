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

use std::{num::NonZeroUsize, time::Duration};

use jiff::Timestamp;
use nautilus_common::{
    clients::DataClient,
    messages::{
        DataEvent,
        data::{CustomDataResponse, DataRequestFailed, DataResponse, RequestCustomData},
    },
};
use nautilus_core::{
    Params, UUID4, UnixNanos, consts::NAUTILUS_USER_AGENT, datetime::try_datetime_to_unix_nanos,
    string::secret::SecretString, time::get_atomic_clock_realtime,
};
use nautilus_gridnews::{
    config::GridNewsDataClientConfig,
    data::GridNewsDataClient,
    news::{GridNewsEvent, GridNewsItem, GridNewsKind},
};
use nautilus_model::{
    data::{CustomData, DataType},
    identifiers::ClientId,
};
use nautilus_network::dst::{
    net::{TcpListener, TcpStream},
    task, time,
};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc::error::TryRecvError,
};
use url::Url;

const START: &str = "2026-11-19T13:00:00Z";
const END: &str = "2026-11-19T16:00:00Z";
const ARTICLE: &str = include_str!("../test_data/article.json");
const RELEASE: &str = include_str!("../test_data/press_release.json");
const TEST_KEY: &str = "gridnews-test-key";
const DEADLINE: Duration = Duration::from_secs(5);

#[rstest]
#[case::blank_key("", None, None, "GridNews API key must contain visible ASCII")]
#[case::header_control_character(
    "key\nvalue",
    None,
    None,
    "GridNews API key must contain visible ASCII"
)]
#[case::insecure_remote_http(
    TEST_KEY,
    Some("http://192.0.2.1"),
    None,
    "GridNews base URL must be an HTTPS or numeric loopback HTTP origin"
)]
#[case::http_credentials(
    TEST_KEY,
    Some("https://test-user:test-password@api.gridnews.io"),
    None,
    "GridNews base URL must be an HTTPS or numeric loopback HTTP origin"
)]
#[case::http_query(
    TEST_KEY,
    Some("https://api.gridnews.io/?token=test-token"),
    None,
    "GridNews base URL must be an HTTPS or numeric loopback HTTP origin"
)]
#[case::unparsable_http(
    TEST_KEY,
    Some("test-password"),
    None,
    "GridNews base URL must be an HTTPS or numeric loopback HTTP origin"
)]
#[case::insecure_remote_ws(
    TEST_KEY,
    None,
    Some("ws://192.0.2.1"),
    "GridNews stream URL must be a WSS or numeric loopback WS origin"
)]
#[case::ws_credentials(
    TEST_KEY,
    None,
    Some("wss://test-user:test-password@stream.gridnews.io"),
    "GridNews stream URL must be a WSS or numeric loopback WS origin"
)]
#[case::ws_path(
    TEST_KEY,
    None,
    Some("wss://stream.gridnews.io/test-token"),
    "GridNews stream URL must be a WSS or numeric loopback WS origin"
)]
#[case::unparsable_ws(
    TEST_KEY,
    None,
    Some("test-password"),
    "GridNews stream URL must be a WSS or numeric loopback WS origin"
)]
fn test_client_rejects_invalid_config(
    #[case] key: &str,
    #[case] base_url_http: Option<&str>,
    #[case] base_url_ws: Option<&str>,
    #[case] reason: &str,
) {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let config = GridNewsDataClientConfig::builder()
        .api_key(SecretString::from(key))
        .maybe_base_url_http(base_url_http.map(Into::into))
        .maybe_base_url_ws(base_url_ws.map(Into::into))
        .build();

    let result = GridNewsDataClient::new(ClientId::new("GRIDNEWS"), &config, sender.into());

    assert_eq!(result.err().unwrap().to_string(), reason);
}

#[rstest]
#[case::zero(0)]
#[case::below_nanosecond_interval(1_000_000_001)]
fn test_client_rejects_invalid_request_rate(#[case] rate: u32) {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let config = GridNewsDataClientConfig::builder()
        .api_key(SecretString::from(TEST_KEY))
        .max_requests_per_second(rate)
        .build();

    let result = GridNewsDataClient::new(ClientId::new("GRIDNEWS"), &config, sender.into());

    assert_eq!(
        result.err().unwrap().to_string(),
        "GridNews max_requests_per_second must be in [1, 1000000000]"
    );
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_search_paces_requests_to_configured_rate() {
    let article: Value = serde_json::from_str(ARTICLE).unwrap();
    let release: Value = serde_json::from_str(RELEASE).unwrap();
    let unavailable = (503, "Retry-After: 0\r\n", String::new());
    let (base_url, peer) = start_peer(vec![
        ok(&page(1, 1, Some(true), &[article])),
        unavailable,
        ok(&page(2, 1, Some(false), &[release])),
    ])
    .await;
    let config = GridNewsDataClientConfig::builder()
        .api_key(SecretString::from(TEST_KEY))
        .base_url_http(base_url)
        .max_requests_per_second(2)
        .build();
    let (mut client, mut events) = connect_client(&config).await;
    let request = search_request(2, None);
    let started = time::Instant::now();

    client.request_data(request.clone()).unwrap();
    let response = custom_response(next_event(&mut events).await);
    let elapsed = started.elapsed();
    let requests = finish_peer(peer).await;
    client.disconnect().await.unwrap();

    let rows = response.data.downcast_ref::<Vec<CustomData>>().unwrap();
    let actual: Vec<_> = rows
        .iter()
        .map(|row| row.data.as_any().downcast_ref::<GridNewsEvent>().unwrap())
        .collect();

    assert_wire_request(&requests[0], 1, 2, None, None);
    assert_wire_request(&requests[1], 2, 2, None, None);
    assert_wire_request(&requests[2], 2, 2, None, None);
    assert_eq!(response.correlation_id, request.request_id);
    assert_eq!(
        actual,
        vec![
            &expected_event(ARTICLE, actual[0].ts_init),
            &expected_event(RELEASE, actual[1].ts_init),
        ],
    );
    // Two requests per second without a burst send the immediate retry one second after the first
    assert!(
        elapsed >= Duration::from_secs(1),
        "retried after {elapsed:?}"
    );
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_search_queued_for_quota_keeps_retry_budget() {
    // At one request per second the last request waits longer than the 20 second retry budget
    const REQUESTS: usize = 22;
    let article: Value = serde_json::from_str(ARTICLE).unwrap();
    let responses = (0..REQUESTS)
        .map(|_| ok(&page(1, 1, Some(false), std::slice::from_ref(&article))))
        .collect();
    let (base_url, peer) = start_peer(responses).await;
    let config = GridNewsDataClientConfig::builder()
        .api_key(SecretString::from(TEST_KEY))
        .base_url_http(base_url)
        .max_requests_per_second(1)
        .build();
    let (mut client, mut events) = connect_client(&config).await;
    let requests: Vec<_> = (0..REQUESTS).map(|_| search_request(1, None)).collect();
    for request in &requests {
        client.request_data(request.clone()).unwrap();
    }

    let mut responses = Vec::new();

    for _ in 0..REQUESTS {
        let response = custom_response(next_event(&mut events).await);
        let rows = response
            .data
            .downcast_ref::<Vec<CustomData>>()
            .unwrap()
            .len();
        responses.push((response.correlation_id.to_string(), rows));
    }

    finish_peer(peer).await;
    client.disconnect().await.unwrap();

    let mut expected: Vec<_> = requests
        .iter()
        .map(|request| (request.request_id.to_string(), 1))
        .collect();
    expected.sort_unstable();
    responses.sort_unstable();
    assert_eq!(responses, expected);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_search_preserves_request_and_clamped_page_boundaries() {
    let article: Value = serde_json::from_str(ARTICLE).unwrap();
    let release: Value = serde_json::from_str(RELEASE).unwrap();
    let mut second_article = article.clone();
    second_article["id"] = json!("news-second");
    second_article["event"] = json!("earnings_call");
    let mut extra_release = release.clone();
    extra_release["id"] = json!("pr-extra");
    let first = page(1, 2, Some(true), &[article, release]);
    let second = page(2, 2, Some(true), &[second_article, extra_release]);
    let (base_url, peer) = start_peer(vec![ok(&first), ok(&second)]).await;
    let (mut client, mut events) = connected_client(&base_url).await;
    let params = serde_json::from_value(json!({
        "keyword": "outlook + output",
        "symbols": "NBAY,OSPY",
        "context": {"label": "correlation"},
    }))
    .unwrap();
    let request = search_request(3, Some(params));
    let requested_at = get_atomic_clock_realtime().get_time_ns();

    client.request_data(request.clone()).unwrap();
    let response = custom_response(next_event(&mut events).await);
    let requests = finish_peer(peer).await;
    client.disconnect().await.unwrap();

    assert_wire_request(
        &requests[0],
        1,
        3,
        Some("outlook + output"),
        Some("NBAY,OSPY"),
    );
    assert_wire_request(
        &requests[1],
        2,
        3,
        Some("outlook + output"),
        Some("NBAY,OSPY"),
    );
    assert_eq!(response.correlation_id, request.request_id);
    assert_eq!(response.client_id, request.client_id);
    assert_eq!(response.venue, None);
    assert_eq!(response.data_type, request.data_type);
    assert_eq!(response.params, request.params);
    assert_eq!(response.start, Some(unix_nanos(START)));
    assert_eq!(response.end, Some(unix_nanos(END)));

    let rows = response.data.downcast_ref::<Vec<CustomData>>().unwrap();
    let actual: Vec<_> = rows
        .iter()
        .map(|row| row.data.as_any().downcast_ref::<GridNewsEvent>().unwrap())
        .collect();
    let expected_article = expected_event(ARTICLE, actual[0].ts_init);
    let expected_release = expected_event(RELEASE, actual[0].ts_init);
    let mut expected_second = expected_event(ARTICLE, response.ts_init);
    expected_second.id = "news-second".into();
    expected_second.kind = GridNewsKind::Other;

    assert_eq!(
        actual,
        vec![&expected_article, &expected_release, &expected_second]
    );
    assert!(actual[0].ts_init >= requested_at);
    assert!(actual[0].ts_init < response.ts_init);
    assert_eq!(
        actual[0].cataloged_at,
        Some(unix_nanos("2026-11-19T14:00:05.456Z"))
    );
    assert_eq!(
        actual[1].cataloged_at,
        Some(unix_nanos("2026-11-19T15:09:26.800Z"))
    );
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_search_complete_empty_response() {
    let (base_url, peer) = start_peer(vec![ok(&page(1, 3, Some(false), &[]))]).await;
    let (mut client, mut events) = connected_client(&base_url).await;
    let request = search_request(3, None);

    client.request_data(request.clone()).unwrap();
    let response = custom_response(next_event(&mut events).await);
    let requests = finish_peer(peer).await;
    client.disconnect().await.unwrap();

    assert_wire_request(&requests[0], 1, 3, None, None);
    assert_eq!(response.correlation_id, request.request_id);
    assert_eq!(response.client_id, request.client_id);
    assert_eq!(response.params, None);
    assert_eq!(response.start, Some(unix_nanos(START)));
    assert_eq!(response.end, Some(unix_nanos(END)));
    assert_eq!(
        response.data.downcast_ref::<Vec<CustomData>>().unwrap(),
        &vec![]
    );
}

#[rstest]
#[case::start_inside_millisecond(
    "2026-11-19T14:00:00.123000001Z",
    END,
    Some("2026-11-19T14:00:00.124Z")
)]
#[case::window_inside_millisecond(
    "2026-11-19T14:00:00.123000001Z",
    "2026-11-19T14:00:00.123999999Z",
    None
)]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_search_rounds_start_up_to_provider_millisecond(
    #[case] start: &str,
    #[case] end: &str,
    #[case] wire_from: Option<&str>,
) {
    let responses = wire_from.map_or_else(Vec::new, |from| {
        let mut body = page(1, 5, Some(false), &[]);
        body["data"]["query"] = json!({"from": from, "to": end});
        vec![ok(&body)]
    });

    let (base_url, peer) = start_peer(responses).await;
    let (mut client, mut events) = connected_client(&base_url).await;
    let mut request = search_request(5, None);
    request.start = Some(start.parse().unwrap());
    request.end = Some(end.parse().unwrap());

    client.request_data(request.clone()).unwrap();
    let response = custom_response(next_event(&mut events).await);
    let requests = finish_peer(peer).await;
    client.disconnect().await.unwrap();

    match wire_from {
        Some(from) => {
            assert_eq!(requests.len(), 1);
            assert_wire_search(&requests[0], from, end, 1, 5, None, None);
        }
        None => assert!(requests.is_empty()),
    }

    assert_eq!(response.correlation_id, request.request_id);
    assert_eq!(response.start, Some(unix_nanos(start)));
    assert_eq!(response.end, Some(unix_nanos(end)));
    assert_eq!(
        response.data.downcast_ref::<Vec<CustomData>>().unwrap(),
        &vec![]
    );
}

#[rstest]
#[case::partial("partial")]
#[case::unknown_tail("unknown")]
#[case::clipped("clipped")]
#[case::changed_bound("changed_bound")]
#[case::wrong_page("wrong_page")]
#[case::changed_page_size("changed_page_size")]
#[case::empty_with_continuation("empty_with_continuation")]
#[case::duplicate("duplicate")]
#[case::published_outside_window("published_outside_window")]
#[case::unknown_completion("unknown_completion")]
#[case::invalid_item("invalid_item")]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_search_rejects_unproved_coverage(#[case] failure: &str) {
    let article: Value = serde_json::from_str(ARTICLE).unwrap();
    let first = page(1, 1, Some(true), std::slice::from_ref(&article));
    let mut second = page(2, 1, Some(false), &[]);

    let reason = match failure {
        "partial" => {
            second["data"]["retrieval"] = json!({
                "completion": "partial",
                "retryable": false,
                "unsearched": {"from": START, "to": "2026-11-19T14:00:00Z"},
            });
            second["data"]["pagination"]["hasMore"] = Value::Null;
            "GridNews search coverage is incomplete. Narrow the requested time window"
        }
        "unknown" => {
            second["data"]["pagination"]["hasMore"] = Value::Null;
            "GridNews search coverage is incomplete. Narrow the requested time window"
        }
        "clipped" => {
            second["data"]["historyLimits"]["appliedDateFilter"] = json!("2026-11-19T14:00:00Z");
            "GridNews search coverage is incomplete. Narrow the requested time window"
        }
        "changed_bound" => {
            second["data"]["query"]["from"] = json!("2026-11-19T14:00:00Z");
            "GridNews search coverage is incomplete. Narrow the requested time window"
        }
        "wrong_page" => {
            second["data"]["pagination"]["page"] = json!(1);
            "GridNews search response has inconsistent pagination"
        }
        "changed_page_size" => {
            second["data"]["pagination"]["limit"] = json!(2);
            "GridNews search response has inconsistent pagination"
        }
        "empty_with_continuation" => {
            second["data"]["pagination"]["hasMore"] = json!(true);
            "GridNews search response has inconsistent pagination"
        }
        "duplicate" => {
            second["data"]["articles"] = json!([article]);
            "GridNews search pagination returned a duplicate item ID"
        }
        "published_outside_window" => {
            let mut outside = article;
            outside["id"] = json!("news-outside-window");
            outside["timestamp"]["publishedAt"] = json!("2026-11-19T16:00:00.000000001Z");
            second["data"]["articles"] = json!([outside]);
            "GridNews search item is outside the requested publication window"
        }
        "unknown_completion" => {
            second["data"]["retrieval"] = json!({"completion": "pending", "retryable": true});
            "GridNews search coverage is incomplete. Narrow the requested time window"
        }
        "invalid_item" => {
            let mut invalid = article;
            invalid["id"] = json!("news-blank-title");
            invalid["title"] = json!(" ");
            second["data"]["articles"] = json!([invalid]);
            "GridNews item title is blank"
        }
        _ => unreachable!(),
    };

    let (base_url, peer) = start_peer(vec![ok(&first), ok(&second)]).await;
    let (mut client, mut events) = connected_client(&base_url).await;
    let request = search_request(3, None);

    client.request_data(request.clone()).unwrap();
    let event = next_event(&mut events).await;
    let requests = finish_peer(peer).await;
    client.disconnect().await.unwrap();

    let failed = failed_response(event);

    assert_wire_request(&requests[0], 1, 3, None, None);
    assert_wire_request(&requests[1], 2, 3, None, None);
    assert_eq!(failed.request_id, request.request_id);
    assert_eq!(failed.reason, reason);
    assert!(failed.response.is_none());
    assert_eq!(events.try_recv().unwrap_err(), TryRecvError::Empty);
}

#[rstest]
#[case::request_timeout(408, "")]
#[case::internal_server_error(500, "")]
#[case::bad_gateway(502, "")]
#[case::service_unavailable(503, "Retry-After: 0\r\n")]
#[case::gateway_timeout(504, "")]
#[case::rate_limit(
    429,
    "Retry-After: 0\r\nX-RateLimit-Remaining: 1\r\nX-RateLimit-Reset: 4102444800\r\n"
)]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_search_retries_same_page(#[case] status: u16, #[case] headers: &'static str) {
    let article: Value = serde_json::from_str(ARTICLE).unwrap();
    let throttled = (status, headers, String::new());
    let first = page(1, 1, Some(true), &[article]);
    let second = page(2, 1, Some(false), &[]);
    let (base_url, peer) = start_peer(vec![ok(&first), throttled, ok(&second)]).await;
    let (mut client, mut events) = connected_client(&base_url).await;
    let request = search_request(2, None);

    client.request_data(request.clone()).unwrap();
    let response = custom_response(next_event(&mut events).await);
    let requests = finish_peer(peer).await;
    client.disconnect().await.unwrap();

    assert_wire_request(&requests[0], 1, 2, None, None);
    assert_wire_request(&requests[1], 2, 2, None, None);
    assert_eq!(requests[1], requests[2]);
    assert_eq!(response.correlation_id, request.request_id);
    assert_eq!(
        response
            .data
            .downcast_ref::<Vec<CustomData>>()
            .unwrap()
            .len(),
        1
    );
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_search_retries_after_transport_failure() {
    let article: Value = serde_json::from_str(ARTICLE).unwrap();
    let (listener, base_url) = bind_peer().await;
    let first = hold_request(listener);
    let (mut client, mut events) = connected_client(&base_url).await;
    let request = search_request(1, None);

    client.request_data(request.clone()).unwrap();
    let (first_request, stream) = time::timeout(DEADLINE, first).await.unwrap().unwrap();
    drop(stream);
    let (_, retry) = start_peer(vec![ok(&page(1, 1, Some(false), &[article]))]).await;
    let response = custom_response(next_event(&mut events).await);
    let requests = finish_peer(retry).await;
    client.disconnect().await.unwrap();

    let rows = response.data.downcast_ref::<Vec<CustomData>>().unwrap();
    let actual: Vec<_> = rows
        .iter()
        .map(|row| row.data.as_any().downcast_ref::<GridNewsEvent>().unwrap())
        .collect();

    assert_wire_request(&first_request, 1, 1, None, None);
    assert_eq!(requests, vec![first_request]);
    assert_eq!(response.correlation_id, request.request_id);
    assert_eq!(actual, vec![&expected_event(ARTICLE, actual[0].ts_init)]);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_search_discards_retryable_partial_rows() {
    let article: Value = serde_json::from_str(ARTICLE).unwrap();
    let mut partial = page(1, 1, None, &[article]);
    partial["data"]["retrieval"] = json!({"completion": "partial", "retryable": true});
    let complete = page(1, 1, Some(false), &[]);
    let (base_url, peer) = start_peer(vec![ok(&partial), ok(&complete)]).await;
    let (mut client, mut events) = connected_client(&base_url).await;
    let request = search_request(1, None);

    client.request_data(request.clone()).unwrap();
    let response = custom_response(next_event(&mut events).await);
    let requests = finish_peer(peer).await;
    client.disconnect().await.unwrap();

    assert_wire_request(&requests[0], 1, 1, None, None);
    assert_eq!(requests[1], requests[0]);
    assert_eq!(response.correlation_id, request.request_id);
    assert_eq!(
        response.data.downcast_ref::<Vec<CustomData>>().unwrap(),
        &vec![]
    );
}

#[rstest]
#[case::redirect(302, "Location: /elsewhere\r\n")]
#[case::unauthorized(401, "")]
#[case::retry_after_exceeds_budget(429, "Retry-After: 60\r\n")]
#[case::quota_reset_exceeds_budget(
    429,
    "X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: 4102444800\r\n"
)]
#[case::quota_reset_outlasts_retry_after(
    429,
    "Retry-After: 0\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: 4102444800\r\n"
)]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_search_terminal_http_failure_redacts_body(
    #[case] status: u16,
    #[case] headers: &'static str,
) {
    let (base_url, peer) = start_peer(vec![(status, headers, TEST_KEY.into())]).await;
    let (mut client, mut events) = connected_client(&base_url).await;
    let request = search_request(1, None);

    client.request_data(request.clone()).unwrap();
    let failed = failed_response(next_event(&mut events).await);
    let requests = finish_peer(peer).await;
    client.disconnect().await.unwrap();

    assert_wire_request(&requests[0], 1, 1, None, None);
    assert_eq!(failed.request_id, request.request_id);
    assert_eq!(failed.reason, format!("GridNews search HTTP {status}"));
    assert!(failed.response.is_none());
}

#[rstest]
#[case::not_json("not_json")]
#[case::failed_status("failed_status")]
#[case::missing_retrieval("missing_retrieval")]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_search_invalid_response_redacts_body(#[case] failure: &str) {
    let mut response = page(1, 1, Some(false), &[]);

    let body = match failure {
        "not_json" => TEST_KEY.to_owned(),
        "failed_status" => {
            response["status"] = json!(TEST_KEY);
            response.to_string()
        }
        "missing_retrieval" => {
            response["data"]
                .as_object_mut()
                .unwrap()
                .remove("retrieval");
            response.to_string()
        }
        _ => unreachable!(),
    };

    let (base_url, peer) = start_peer(vec![(200, "", body)]).await;
    let (mut client, mut events) = connected_client(&base_url).await;
    let request = search_request(1, None);

    client.request_data(request.clone()).unwrap();
    let failed = failed_response(next_event(&mut events).await);
    let requests = finish_peer(peer).await;
    client.disconnect().await.unwrap();

    assert_wire_request(&requests[0], 1, 1, None, None);
    assert_eq!(failed.request_id, request.request_id);
    assert_eq!(failed.reason, "GridNews search response has invalid fields");
    assert!(failed.response.is_none());
    assert_eq!(events.try_recv().unwrap_err(), TryRecvError::Empty);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_disconnect_fails_pending_request_once() {
    let (listener, base_url) = bind_peer().await;
    let peer = hold_request(listener);

    let (mut client, mut events) = connected_client(&base_url).await;
    let request = search_request(1, None);

    client.request_data(request.clone()).unwrap();
    let (wire_request, _stream) = time::timeout(DEADLINE, peer).await.unwrap().unwrap();
    let duplicate = client.request_data(request.clone()).unwrap_err();
    client.disconnect().await.unwrap();
    let failed = failed_response(next_event(&mut events).await);

    assert_wire_request(&wire_request, 1, 1, None, None);
    assert_eq!(duplicate.to_string(), "Duplicate GridNews request ID");
    assert!(client.is_disconnected());
    assert_eq!(failed.request_id, request.request_id);
    assert_eq!(failed.reason, "GridNews client disconnected");
    assert!(failed.response.is_none());
    assert_eq!(events.try_recv().unwrap_err(), TryRecvError::Empty);

    client.connect().await.unwrap();
    assert!(client.is_connected());
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_drop_fails_pending_request_once() {
    let (listener, base_url) = bind_peer().await;
    let peer = hold_request(listener);
    let (client, mut events) = connected_client(&base_url).await;
    let request = search_request(1, None);

    client.request_data(request.clone()).unwrap();
    let (wire_request, _stream) = time::timeout(DEADLINE, peer).await.unwrap().unwrap();
    drop(client);
    let failed = failed_response(next_event(&mut events).await);
    let next = time::timeout(DEADLINE, events.recv()).await.unwrap();

    assert_wire_request(&wire_request, 1, 1, None, None);
    assert_eq!(failed.request_id, request.request_id);
    assert_eq!(failed.reason, "GridNews client disconnected");
    assert!(failed.response.is_none());
    assert!(next.is_none());
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_search_honors_retry_after_with_stalled_body() {
    let (listener, base_url) = bind_peer().await;
    let peer = hold_request(listener);
    let (mut client, mut events) = connected_client(&base_url).await;
    let request = search_request(1, None);

    client.request_data(request.clone()).unwrap();
    let (wire_request, mut stream) = time::timeout(DEADLINE, peer).await.unwrap().unwrap();
    stream
        .write_all(
            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 1\r\n\r\n",
        )
        .await
        .unwrap();
    stream.flush().await.unwrap();
    let event = time::timeout(Duration::from_secs(15), events.recv())
        .await
        .unwrap()
        .unwrap();
    let failed = failed_response(event);
    client.disconnect().await.unwrap();

    assert_wire_request(&wire_request, 1, 1, None, None);
    assert_eq!(failed.request_id, request.request_id);
    assert_eq!(failed.reason, "GridNews search HTTP 429");
    assert!(failed.response.is_none());
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_search_rejects_wrong_route_and_unbounded_commands() {
    let (mut client, mut events) = connected_client("http://127.0.0.1:9").await;
    let valid = search_request(5, None);
    let mut request = valid.clone();
    request.client_id = ClientId::new("OTHER");
    let wrong_client = client.request_data(request).unwrap_err();

    let mut request = valid.clone();
    request.data_type = DataType::new("OtherEvent", None, None);
    let wrong_type = client.request_data(request).unwrap_err();

    let mut request = valid.clone();
    request.start = None;
    let no_start = client.request_data(request).unwrap_err();

    let mut request = valid.clone();
    request.end = None;
    let no_end = client.request_data(request).unwrap_err();

    let mut request = valid.clone();
    request.start = valid.end;
    request.end = valid.start;
    let reversed = client.request_data(request).unwrap_err();

    let mut request = valid.clone();
    request.limit = None;
    let no_limit = client.request_data(request).unwrap_err();

    let mut request = valid.clone();
    request.params = Some(serde_json::from_value(json!({"symbols": 12})).unwrap());
    let invalid_symbols = client.request_data(request).unwrap_err();

    let mut request = valid;
    request.params = Some(serde_json::from_value(json!({"symbol": "NVDA"})).unwrap());
    let subscription_symbol = client.request_data(request).unwrap_err();
    client.disconnect().await.unwrap();

    assert_eq!(client.client_id(), ClientId::new("GRIDNEWS"));
    assert_eq!(client.venue(), None);
    assert!(!client.allows_implicit_default_routing());
    assert_eq!(
        wrong_client.to_string(),
        "Invalid GridNews request client ID"
    );
    assert_eq!(wrong_type.to_string(), "Invalid GridNews request data type");
    assert_eq!(
        no_start.to_string(),
        "GridNews search requires a start bound"
    );
    assert_eq!(no_end.to_string(), "GridNews search requires an end bound");
    assert_eq!(reversed.to_string(), "GridNews search start exceeds end");
    assert_eq!(
        no_limit.to_string(),
        "GridNews search requires a nonzero result limit"
    );
    assert_eq!(
        invalid_symbols.to_string(),
        "GridNews search parameter 'symbols' must be a nonempty string"
    );
    assert_eq!(
        subscription_symbol.to_string(),
        "GridNews search parameter 'symbol' is unsupported, use 'symbols'"
    );
    assert_eq!(events.try_recv().unwrap_err(), TryRecvError::Empty);
}

fn search_request(limit: usize, params: Option<Params>) -> RequestCustomData {
    RequestCustomData::new(
        ClientId::new("GRIDNEWS"),
        DataType::new("GridNewsEvent", None, None),
        Some(START.parse().unwrap()),
        Some(END.parse().unwrap()),
        NonZeroUsize::new(limit),
        UUID4::new(),
        UnixNanos::from(7),
        params,
    )
}

async fn connected_client(
    base_url: &str,
) -> (
    GridNewsDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let config = GridNewsDataClientConfig::builder()
        .api_key(SecretString::from(TEST_KEY))
        .base_url_http(base_url.into())
        .build();
    connect_client(&config).await
}

async fn connect_client(
    config: &GridNewsDataClientConfig,
) -> (
    GridNewsDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut client =
        GridNewsDataClient::new(ClientId::new("GRIDNEWS"), config, sender.into()).unwrap();
    client.connect().await.unwrap();
    (client, receiver)
}

async fn start_peer(
    responses: Vec<(u16, &'static str, String)>,
) -> (String, task::JoinHandle<Vec<String>>) {
    let (listener, base_url) = bind_peer().await;

    let peer = task::spawn(async move {
        let mut requests = Vec::new();

        for (status, headers, body) in responses {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            requests.push(request);

            let response = format!(
                "HTTP/1.1 {status} Response\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
                body.len(),
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
        }

        requests
    });

    (base_url, peer)
}

async fn bind_peer() -> (TcpListener, String) {
    #[cfg(all(feature = "simulation", madsim))]
    let address = "127.0.0.1:19367";
    #[cfg(all(feature = "simulation", madsim))]
    let listener = TcpListener::bind(address).await.unwrap();
    #[cfg(not(all(feature = "simulation", madsim)))]
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    #[cfg(not(all(feature = "simulation", madsim)))]
    let address = listener.local_addr().unwrap();
    (listener, format!("http://{address}"))
}

fn hold_request(listener: TcpListener) -> task::JoinHandle<(String, TcpStream)> {
    task::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let wire_request = read_request(&mut stream).await;
        (wire_request, stream)
    })
}

async fn read_request(stream: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        bytes.push(stream.read_u8().await.unwrap());
    }

    String::from_utf8(bytes).unwrap()
}

async fn finish_peer(peer: task::JoinHandle<Vec<String>>) -> Vec<String> {
    time::timeout(DEADLINE, peer).await.unwrap().unwrap()
}

async fn next_event(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> DataEvent {
    time::timeout(DEADLINE, receiver.recv())
        .await
        .unwrap()
        .unwrap()
}

fn custom_response(event: DataEvent) -> CustomDataResponse {
    let DataEvent::Response(DataResponse::Data(response)) = event else {
        panic!("expected GridNews custom data response, received {event:?}");
    };

    response
}

fn failed_response(event: DataEvent) -> DataRequestFailed {
    let DataEvent::RequestFailed(failed) = event else {
        panic!("expected GridNews request failure, received {event:?}");
    };

    failed
}

fn ok(body: &Value) -> (u16, &'static str, String) {
    (200, "", body.to_string())
}

fn page(number: u16, size: usize, has_more: Option<bool>, articles: &[Value]) -> Value {
    json!({
        "status": "success",
        "data": {
            "articles": articles,
            "pagination": {"page": number, "limit": size, "hasMore": has_more},
            "retrieval": {"completion": "complete", "retryable": false},
            "query": {"from": START, "to": END},
            "historyLimits": {"maxHistoryDays": "unlimited", "appliedDateFilter": null},
        },
    })
}

fn assert_wire_request(
    request: &str,
    page: u16,
    page_size: usize,
    keyword: Option<&str>,
    symbols: Option<&str>,
) {
    assert_wire_search(request, START, END, page, page_size, keyword, symbols);
}

fn assert_wire_search(
    request: &str,
    from: &str,
    to: &str,
    page: u16,
    page_size: usize,
    keyword: Option<&str>,
    symbols: Option<&str>,
) {
    let mut lines = request.split("\r\n");
    let request_line = lines.next().unwrap();
    let target = request_line
        .strip_prefix("GET ")
        .unwrap()
        .strip_suffix(" HTTP/1.1")
        .unwrap();
    let url = Url::parse(&format!("http://127.0.0.1{target}")).unwrap();
    let mut expected = Vec::new();
    if let Some(keyword) = keyword {
        expected.push(("q".into(), keyword.into()));
    }

    if let Some(symbols) = symbols {
        expected.push(("symbols".into(), symbols.into()));
    }

    expected.extend([
        ("from".into(), from.into()),
        ("to".into(), to.into()),
        ("limit".into(), page_size.to_string()),
        ("page".into(), page.to_string()),
    ]);
    let headers: Vec<_> = lines.collect();

    assert_eq!(url.path(), "/api/query/search");
    assert_eq!(url.query_pairs().into_owned().collect::<Vec<_>>(), expected);
    assert!(headers.contains(&"x-api-key: gridnews-test-key"));
    assert!(headers.contains(&"accept: application/json"));
    assert!(headers.contains(&format!("user-agent: {NAUTILUS_USER_AGENT}").as_str()));
}

fn expected_event(input: &str, observed_at: UnixNanos) -> GridNewsEvent {
    serde_json::from_str::<GridNewsItem>(input)
        .unwrap()
        .into_event(observed_at)
        .unwrap()
}

fn unix_nanos(value: &str) -> UnixNanos {
    try_datetime_to_unix_nanos(value.parse::<Timestamp>().unwrap()).unwrap()
}
