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

use futures_util::{FutureExt, SinkExt, StreamExt};
use jiff::Timestamp;
use nautilus_common::{
    cache::{Cache, CacheView},
    clients::DataClient,
    clock::VirtualClock,
    factories::DataClientFactory,
    live::runner::set_data_event_sender,
    messages::{
        DataEvent,
        data::{SubscribeCustomData, UnsubscribeCustomData},
    },
    testing::wait_until_async,
};
use nautilus_core::{
    Params, UUID4, UnixNanos, consts::NAUTILUS_USER_AGENT, string::secret::SecretString,
    time::get_atomic_clock_realtime,
};
use nautilus_gridnews::{
    config::GridNewsDataClientConfig,
    factories::GridNewsDataClientFactory,
    news::{GridNewsEvent, GridNewsItem},
};
use nautilus_model::{
    data::{CustomDataTrait, Data, DataType},
    identifiers::ClientId,
};
use nautilus_network::dst::{
    net::{TcpListener, TcpStream},
    time,
};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc::{UnboundedReceiver, unbounded_channel},
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
        http::{StatusCode, header::USER_AGENT},
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};
use url::Url;

const STREAM_PEER_PORT: u16 = 19368;
const CATALOG_PEER_PORT: u16 = 19369;
// Simulated time is free, so the simulation deadline also covers the longest client delay
const DEADLINE: Duration = if cfg!(all(feature = "simulation", madsim)) {
    Duration::from_secs(60)
} else {
    Duration::from_secs(3)
};
const TEST_KEY: &str = "gridnews-test-key";
const CLIENT_NAME: &str = "NEWS";
const ARTICLE: &str = include_str!("../test_data/article.json");
const RELEASE: &str = include_str!("../test_data/press_release.json");

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_factory_stream_filters_news_and_gates_replacement_and_clear() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    client.connect().await.unwrap();

    let mut blank = subscribe("  ");
    assert_eq!(
        client.subscribe(blank.clone()).unwrap_err().to_string(),
        "GridNews requires one nonempty symbol",
    );
    assert_eq!(
        client
            .subscribe(subscribe("NBAY,OSPY"))
            .unwrap_err()
            .to_string(),
        "GridNews requires one nonempty symbol",
    );
    blank.client_id = Some(ClientId::new("WRONG"));
    assert_eq!(
        client.subscribe(blank).unwrap_err().to_string(),
        "Invalid GridNews subscription client ID",
    );
    let mut wrong_unsubscribe = unsubscribe();
    wrong_unsubscribe.client_id = Some(ClientId::new("WRONG"));
    assert_eq!(
        client
            .unsubscribe(&wrong_unsubscribe)
            .unwrap_err()
            .to_string(),
        "Invalid GridNews subscription client ID",
    );
    let mut identified = subscribe("NBAY");

    identified.data_type = DataType::new(
        GridNewsEvent::type_name_static(),
        None,
        Some("desk".to_owned()),
    );

    assert_eq!(
        client.subscribe(identified).unwrap_err().to_string(),
        "GridNews subscriptions require the GridNewsEvent data type without metadata or identifier",
    );
    client.subscribe(subscribe(" nbay ")).unwrap();

    let mut peer = accept(&listener).await;
    assert_subscribe(&mut peer, "NBAY").await;
    let article: Value = serde_json::from_str(ARTICLE).unwrap();
    let mut unacknowledged = article.clone();
    unacknowledged["id"] = json!("before-ack");
    send(&mut peer, unacknowledged).await;
    acknowledge(&mut peer, "OSPY").await;
    send(&mut peer, article.clone()).await;
    barrier(&mut peer).await;
    assert!(events.try_recv().is_err());

    acknowledge(&mut peer, "NBAY").await;
    let from = now();
    send(&mut peer, article.clone()).await;
    assert_news(&mut events, article.clone(), from).await;

    client.subscribe(subscribe("OSPY")).unwrap();
    assert_subscribe(&mut peer, "OSPY").await;
    send(&mut peer, article.clone()).await;
    send(
        &mut peer,
        json!({"type": "error", "message": "filter rejected"}),
    )
    .await;
    send(&mut peer, article.clone()).await;
    barrier(&mut peer).await;
    assert!(events.try_recv().is_err());

    client.subscribe(subscribe("OSPY")).unwrap();
    assert_subscribe(&mut peer, "OSPY").await;
    acknowledge(&mut peer, "OSPY").await;
    send(&mut peer, article.clone()).await;
    let mut release: Value = serde_json::from_str(RELEASE).unwrap();
    release["description"] = json!("x".repeat(
        132_472 - release.to_string().len() + release["description"].to_string().len() - 2
    ));
    assert_eq!(release.to_string().len(), 132_472);
    let from = now();
    send(&mut peer, release.clone()).await;
    assert_news(&mut events, release.clone(), from).await;

    client.unsubscribe(&unsubscribe()).unwrap();
    let message = receive(&mut peer).await;
    assert_eq!(message, json!({"type": "unsubscribe"}));
    send(&mut peer, release).await;
    send(&mut peer, json!({"type": "unsubscribed"})).await;
    assert_closed(&mut peer).await;
    assert!(events.try_recv().is_err());

    client.subscribe(subscribe("NBAY")).unwrap();
    let mut next = accept(&listener).await;
    assert_subscribe(&mut next, "NBAY").await;
    within(client.disconnect()).await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_factory_stream_accepts_provider_canonical_symbol() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    client.connect().await.unwrap();
    client.subscribe(subscribe("nbay-a")).unwrap();

    let mut peer = accept(&listener).await;
    assert_subscribe(&mut peer, "NBAY-A").await;
    acknowledge(&mut peer, "NBAY.A").await;
    let article: Value = serde_json::from_str(ARTICLE).unwrap();
    let from = now();
    send(&mut peer, article.clone()).await;

    assert_news(&mut events, article, from).await;
    within(client.disconnect()).await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_factory_stream_unsubscribe_while_subscribe_is_pending() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();

    let mut peer = accept(&listener).await;
    assert_subscribe(&mut peer, "NBAY").await;
    client.unsubscribe(&unsubscribe()).unwrap();
    acknowledge(&mut peer, "NBAY").await;

    let message = receive(&mut peer).await;
    assert_eq!(message, json!({"type": "unsubscribe"}));
    let article: Value = serde_json::from_str(ARTICLE).unwrap();
    send(&mut peer, article).await;
    send(
        &mut peer,
        json!({"type": "error", "message": "clear rejected"}),
    )
    .await;
    assert_closed(&mut peer).await;
    assert!(events.try_recv().is_err());
    within(client.disconnect()).await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_live_stream_skips_invalid_input() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    let mut invalid = stream_item("blank-title", Some("1-0:0"), false);
    invalid["title"] = json!(" ");
    let valid = stream_item("valid", Some("2-0:0"), false);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();

    let mut peer = accept(&listener).await;
    assert_subscribe(&mut peer, "NBAY").await;
    acknowledge(&mut peer, "NBAY").await;
    let from = now();
    send_text(&mut peer, "not json").await;
    send(&mut peer, invalid).await;
    send(&mut peer, valid.clone()).await;
    assert_news(&mut events, valid, from).await;
    assert!(events.try_recv().is_err());
    within(client.disconnect()).await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_factory_stream_replays_in_order_then_restarts() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    let first_item = stream_item("first", Some("1-0:0"), false);
    let missed = stream_item("missed", Some("2-0:0"), true);
    let last = stream_item("last", Some("3-0:0"), false);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();

    let mut first = accept(&listener).await;
    assert_subscribe(&mut first, "NBAY").await;
    acknowledge(&mut first, "NBAY").await;
    let from = now();
    send(&mut first, first_item.clone()).await;
    assert_news(&mut events, first_item.clone(), from).await;
    within(first.close(None)).await.unwrap();

    let mut second = accept(&listener).await;
    assert_resume(&mut second, "1-0:0").await;
    send(&mut second, stream_item("before-ack", Some("9-0:0"), true)).await;
    acknowledge(&mut second, "NBAY").await;
    let from = now();
    send(&mut second, stream_item("first", Some("1-0:0"), true)).await;
    send(&mut second, missed.clone()).await;
    send(
        &mut second,
        json!({"type": "replay_complete", "complete": true}),
    )
    .await;
    send(&mut second, stream_item("missed", Some("2-0:0"), false)).await;
    send(&mut second, last.clone()).await;

    assert_news(&mut events, missed, from).await;
    assert_news(&mut events, last, from).await;
    assert!(events.try_recv().is_err());

    within(second.close(None)).await.unwrap();
    let mut third = accept(&listener).await;
    assert_resume(&mut third, "3-0:0").await;
    within(client.disconnect()).await.unwrap();
    assert_closed(&mut third).await;
    assert!(client.is_disconnected());
    assert_eq!(
        client.subscribe(subscribe("NBAY")).unwrap_err().to_string(),
        "GridNews client is disconnected",
    );

    within(client.connect()).await.unwrap();
    client.subscribe(subscribe("OSPY")).unwrap();
    let mut fourth = accept(&listener).await;
    assert_subscribe(&mut fourth, "OSPY").await;
    acknowledge(&mut fourth, "OSPY").await;
    let release: Value = serde_json::from_str(RELEASE).unwrap();
    let from = now();
    send(&mut fourth, release.clone()).await;
    assert_news(&mut events, release, from).await;
    within(client.disconnect()).await.unwrap();
}

#[rstest]
#[case::disconnect(None)]
#[case::temporary_unavailability(Some(json!({
    "type": "replay_complete", "complete": false, "error": "replay_unavailable"
})))]
#[case::live_before_completion(Some(stream_item("premature-live", Some("9-0:0"), false)))]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_incomplete_replay_retries_confirmed_cursor(#[case] interruption: Option<Value>) {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    let first_item = stream_item("first", Some("1-0:0"), false);
    let replayed = stream_item("replayed", Some("2-0:0"), true);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();

    let mut first = accept(&listener).await;
    assert_subscribe(&mut first, "NBAY").await;
    acknowledge(&mut first, "NBAY").await;
    let from = now();
    send(&mut first, first_item.clone()).await;
    let unlogged = stream_item("unlogged", None, false);
    let mut unavailable = stream_item("unavailable", Some("7-0:0"), false);
    unavailable["stream"]["replayAvailable"] = json!(false);
    let mut unmatched = stream_item("unmatched", Some("8-0:0"), false);
    unmatched["symbols"] = json!(["OSPY"]);
    send(&mut first, unlogged.clone()).await;
    send(&mut first, unavailable.clone()).await;
    send(&mut first, unmatched).await;
    assert_news(&mut events, first_item, from).await;
    assert_news(&mut events, unlogged, from).await;
    assert_news(&mut events, unavailable, from).await;
    within(first.close(None)).await.unwrap();

    let mut second = accept(&listener).await;
    assert_resume(&mut second, "1-0:0").await;
    acknowledge(&mut second, "NBAY").await;
    let from = now();
    send(&mut second, replayed.clone()).await;
    assert_news(&mut events, replayed.clone(), from).await;

    if let Some(frame) = interruption {
        send(&mut second, frame).await;
    } else {
        within(second.close(None)).await.unwrap();
    }

    let mut third = accept(&listener).await;
    assert_resume(&mut third, "1-0:0").await;
    acknowledge(&mut third, "NBAY").await;
    send(&mut third, replayed).await;
    send(
        &mut third,
        json!({"type": "replay_complete", "complete": true}),
    )
    .await;
    barrier(&mut third).await;
    assert!(events.try_recv().is_err());

    within(third.close(None)).await.unwrap();
    let mut fourth = accept(&listener).await;
    assert_resume(&mut fourth, "2-0:0").await;
    within(client.disconnect()).await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_replay_skips_invalid_item_and_commits_cursor() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    let mut invalid = stream_item("blank-title", Some("2-0:0"), true);
    invalid["title"] = json!(" ");
    let replayed = stream_item("replayed", Some("3-0:0"), true);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();
    establish_cursor(&listener, &mut events, "1-0:0", None).await;

    let mut second = accept(&listener).await;
    assert_resume(&mut second, "1-0:0").await;
    acknowledge(&mut second, "NBAY").await;
    let from = now();
    send(&mut second, invalid).await;
    send(&mut second, replayed.clone()).await;
    send(
        &mut second,
        json!({"type": "replay_complete", "complete": true}),
    )
    .await;
    assert_news(&mut events, replayed, from).await;
    barrier(&mut second).await;
    within(second.close(None)).await.unwrap();

    let mut third = accept(&listener).await;
    assert_resume(&mut third, "3-0:0").await;
    assert!(events.try_recv().is_err());
    within(client.disconnect()).await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_replay_retries_after_unparsable_frame() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    let replayed = stream_item("replayed", Some("2-0:0"), true);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();
    establish_cursor(&listener, &mut events, "1-0:0", None).await;

    let mut second = accept(&listener).await;
    assert_resume(&mut second, "1-0:0").await;
    acknowledge(&mut second, "NBAY").await;
    let from = now();
    send(&mut second, replayed.clone()).await;
    assert_news(&mut events, replayed, from).await;
    send_text(&mut second, "not json").await;
    assert_closed(&mut second).await;

    let mut third = accept(&listener).await;
    assert_resume(&mut third, "1-0:0").await;
    assert!(events.try_recv().is_err());
    within(client.disconnect()).await.unwrap();
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_replay_rate_limit_delays_resume() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();
    establish_cursor(&listener, &mut events, "1-0:0", None).await;

    let mut second = accept(&listener).await;
    assert_resume(&mut second, "1-0:0").await;
    acknowledge(&mut second, "NBAY").await;
    let limited_at = time::Instant::now();
    send(&mut second, replay_error("replay_rate_limited")).await;
    let mut third = accept(&listener).await;
    let elapsed = limited_at.elapsed();
    assert_resume(&mut third, "1-0:0").await;

    assert!(
        elapsed >= Duration::from_secs(10),
        "resumed after {elapsed:?}"
    );
    within(client.disconnect()).await.unwrap();
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_replay_deadline_extends_with_progress() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();
    establish_cursor(&listener, &mut events, "1-0:0", None).await;

    let mut second = accept(&listener).await;
    assert_resume(&mut second, "1-0:0").await;
    acknowledge(&mut second, "NBAY").await;
    let early = stream_item("early", Some("2-0:0"), true);
    let late = stream_item("late", Some("3-0:0"), true);
    time::sleep(Duration::from_secs(6)).await;
    let from = now();
    send(&mut second, early.clone()).await;
    assert_news(&mut events, early, from).await;
    time::sleep(Duration::from_secs(6)).await;
    let late_sent_at = time::Instant::now();
    let from = now();
    send(&mut second, late.clone()).await;
    assert_news(&mut events, late, from).await;
    assert_closed(&mut second).await;
    let idle = late_sent_at.elapsed();
    let mut third = accept(&listener).await;
    assert_resume(&mut third, "1-0:0").await;

    assert!(
        idle >= Duration::from_secs(10),
        "replay closed after {idle:?}"
    );
    assert!(events.try_recv().is_err());
    within(client.disconnect()).await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_filter_change_discards_cursor_and_seen_ids() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    let item = stream_item("shared", Some("1-0:0"), false);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();

    let mut first = accept(&listener).await;
    assert_subscribe(&mut first, "NBAY").await;
    acknowledge(&mut first, "NBAY").await;
    let from = now();
    send(&mut first, item.clone()).await;
    assert_news(&mut events, item.clone(), from).await;
    within(first.close(None)).await.unwrap();

    let mut second = accept(&listener).await;
    assert_resume(&mut second, "1-0:0").await;
    acknowledge(&mut second, "NBAY").await;
    barrier(&mut second).await;
    client.unsubscribe(&unsubscribe()).unwrap();
    client.subscribe(subscribe("OSPY")).unwrap();

    let mut third = accept(&listener).await;
    assert_subscribe(&mut third, "OSPY").await;
    acknowledge(&mut third, "OSPY").await;
    let mut shared = stream_item("shared", Some("2-0:0"), false);
    shared["symbols"] = json!(["OSPY"]);
    let from = now();
    send(&mut third, item.clone()).await;
    send(&mut third, shared.clone()).await;
    assert_news(&mut events, shared, from).await;

    client.unsubscribe(&unsubscribe()).unwrap();
    assert_eq!(receive(&mut third).await, json!({"type": "unsubscribe"}));
    send(&mut third, json!({"type": "unsubscribed"})).await;
    assert_closed(&mut third).await;
    client.subscribe(subscribe("NBAY")).unwrap();

    let mut fourth = accept(&listener).await;
    assert_subscribe(&mut fourth, "NBAY").await;
    acknowledge(&mut fourth, "NBAY").await;
    let from = now();
    send(&mut fourth, item.clone()).await;
    assert_news(&mut events, item, from).await;
    assert!(events.try_recv().is_err());
    within(client.disconnect()).await.unwrap();
}

#[rstest]
#[case::expired_cursor(Some("replay_gap"), "complete", false)]
#[case::invalid_cursor(Some("invalid_cursor"), "complete", false)]
#[case::replay_limit(Some("replay_limit_exceeded"), "complete", false)]
#[case::truncated_replay(Some("replay_window_truncated"), "partial", false)]
#[case::clipped_catalog(Some("replay_gap"), "complete", true)]
#[case::no_cursor(None, "complete", false)]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_terminal_replay_uses_bounded_catalog_backfill(
    #[case] error: Option<&str>,
    #[case] completion: &str,
    #[case] clipped: bool,
) {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (catalog, catalog_addr) = bind_peer(CATALOG_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, Some(&catalog_addr));
    let from = Timestamp::from_second(now().to_datetime_utc().as_second() - 120).unwrap();
    let cataloged = from.checked_add(Duration::from_secs(1)).unwrap();
    let mut first_item = stream_item("first", error.map(|_| "1-0:0"), false);
    first_item["timestamp"]["catalogedAt"] = json!(from);
    let mut late = stream_item("late-discovery", None, false);
    late["timestamp"]["publishedAt"] = json!(from.checked_sub(Duration::from_secs(300)).unwrap());
    late["timestamp"]["catalogedAt"] = json!(cataloged);
    let mut withheld = late.clone();
    withheld["id"] = json!("withheld");
    withheld["stream"]["broadcast"] = json!(false);
    let mut invalid = late.clone();
    invalid["id"] = json!("blank-title");
    invalid["title"] = json!(" ");

    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();
    let mut first = accept(&listener).await;
    assert_subscribe(&mut first, "NBAY").await;
    acknowledge(&mut first, "NBAY").await;
    let observed_at = now();
    send(&mut first, first_item.clone()).await;
    assert_news(&mut events, first_item.clone(), observed_at).await;
    if error == Some("replay_gap") && !clipped {
        let mut duplicate = first_item.clone();
        duplicate["timestamp"]["catalogedAt"] = Value::Null;
        send(&mut first, duplicate).await;
    }

    within(first.close(None)).await.unwrap();

    if let Some(error) = error {
        let mut second = accept(&listener).await;
        assert_resume(&mut second, "1-0:0").await;
        acknowledge(&mut second, "NBAY").await;

        if error == "replay_window_truncated" {
            let retained = stream_item("retained-replay", Some("3-0:0"), true);
            let observed_at = now();
            send(&mut second, retained.clone()).await;
            assert_news(&mut events, retained, observed_at).await;
        }

        send(
            &mut second,
            json!({"type": "replay_complete", "complete": false, "error": error}),
        )
        .await;
        assert_closed(&mut second).await;
    }

    let (connection, query) = catalog_request(&catalog).await;
    let to = query.get("to").unwrap();
    assert_eq!(
        query,
        [
            ("from".to_string(), from.to_string()),
            ("includePressReleases".to_string(), "true".to_string()),
            ("limit".to_string(), "100".to_string()),
            ("symbols".to_string(), "NBAY".to_string()),
            ("to".to_string(), to.clone()),
        ]
        .into_iter()
        .collect(),
    );

    let observed_at = now();
    send_catalog_page(
        connection,
        json!({
            "articles": [first_item, withheld, invalid],
            "retrieval": {"completion": "complete", "retryable": false},
            "pagination": {"limit": 100, "hasMore": true, "cursor": "catalog-1"},
            "window": {"from": from, "to": to},
        }),
    )
    .await;
    let (connection, page_query) = catalog_request(&catalog).await;
    assert_eq!(
        page_query,
        [
            ("cursor".to_string(), "catalog-1".to_string()),
            ("includePressReleases".to_string(), "true".to_string()),
            ("limit".to_string(), "100".to_string()),
            ("symbols".to_string(), "NBAY".to_string()),
            ("to".to_string(), to.clone()),
        ]
        .into_iter()
        .collect(),
    );
    assert!(events.try_recv().is_err());

    let end = if clipped {
        cataloged.to_string()
    } else {
        to.clone()
    };

    send_catalog_page(
        connection,
        json!({
            "articles": [late.clone()],
            "retrieval": {"completion": completion, "retryable": false},
            "pagination": {"limit": 100, "hasMore": false, "cursor": "catalog-2"},
            "window": {"from": from, "to": end},
        }),
    )
    .await;

    let mut third = accept(&listener).await;
    assert_subscribe(&mut third, "NBAY").await;
    acknowledge(&mut third, "NBAY").await;
    let last = stream_item("after-gap", Some("4-0:0"), false);
    send(&mut third, last.clone()).await;

    if completion == "complete" && !clipped {
        assert_news(&mut events, late, observed_at).await;
    }

    assert_news(&mut events, last, observed_at).await;
    assert!(events.try_recv().is_err());
    within(client.disconnect()).await.unwrap();
}

#[cfg(all(feature = "simulation", madsim))]
#[rstest]
fn test_backfill_end_bounds_next_backfill() {
    run_scoped_simulation(check_backfill_end_bounds_next_backfill());
}

#[cfg(not(all(feature = "simulation", madsim)))]
#[tokio::test]
async fn test_backfill_end_bounds_next_backfill() {
    check_backfill_end_bounds_next_backfill().await;
}

async fn check_backfill_end_bounds_next_backfill() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (catalog, catalog_addr) = bind_peer(CATALOG_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, Some(&catalog_addr));
    let from = catalog_start();
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();
    establish_cursor(&listener, &mut events, "1-0:0", Some(from)).await;

    let mut second = accept(&listener).await;
    assert_resume(&mut second, "1-0:0").await;
    acknowledge(&mut second, "NBAY").await;
    send(&mut second, replay_error("replay_gap")).await;
    let (connection, query) = catalog_request(&catalog).await;
    let end = query["to"].clone();
    send_catalog_page(connection, catalog_page(&[], false, "catalog", from, &end)).await;

    let mut third = accept(&listener).await;
    assert_subscribe(&mut third, "NBAY").await;
    acknowledge(&mut third, "NBAY").await;
    barrier(&mut third).await;
    within(third.close(None)).await.unwrap();

    // Reconnect backoff puts this backfill at least one second after the previous window end
    let (connection, failed_query) = catalog_request(&catalog).await;
    send_catalog_response(connection, "400 Bad Request", "").await;

    let mut fourth = accept(&listener).await;
    assert_subscribe(&mut fourth, "NBAY").await;
    acknowledge(&mut fourth, "NBAY").await;
    barrier(&mut fourth).await;
    within(fourth.close(None)).await.unwrap();

    let (connection, next_query) = catalog_request(&catalog).await;
    let next_from: Timestamp = end.parse().unwrap();
    send_catalog_page(
        connection,
        catalog_page(&[], false, "catalog", next_from, &next_query["to"]),
    )
    .await;
    let mut fifth = accept(&listener).await;
    assert_subscribe(&mut fifth, "NBAY").await;

    assert_eq!(query["from"], from.to_string());
    assert_eq!(failed_query["from"], end);
    assert_eq!(next_query["from"], end);
    assert!(events.try_recv().is_err());
    within(client.disconnect()).await.unwrap();
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_retry_budget_gap_backfills_then_subscribes_fresh() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (catalog, catalog_addr) = bind_peer(CATALOG_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, Some(&catalog_addr));
    let from = catalog_start();
    let late = catalog_row("late-discovery", from, 1);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();
    establish_cursor(&listener, &mut events, "1-0:0", Some(from)).await;

    exhaust_replay_budget(&listener).await;
    let (connection, query) = catalog_request(&catalog).await;
    let observed_at = now();
    send_catalog_page(
        connection,
        catalog_page(
            std::slice::from_ref(&late),
            false,
            "catalog",
            from,
            &query["to"],
        ),
    )
    .await;
    assert_news(&mut events, late, observed_at).await;
    let mut next = accept(&listener).await;
    assert_subscribe(&mut next, "NBAY").await;

    assert_eq!(query["from"], from.to_string());
    assert!(events.try_recv().is_err());
    within(client.disconnect()).await.unwrap();
}

#[rstest]
#[case::http_error("http_error")]
#[case::page_limit("page_limit")]
#[case::blank_cursor("blank_cursor")]
#[case::repeated_cursor("repeated_cursor")]
#[case::out_of_order("out_of_order")]
#[case::symbol_mismatch("symbol_mismatch")]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_failed_backfill_after_terminal_gap_subscribes_fresh(#[case] failure: &str) {
    check_failed_backfill(false, failure).await;
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_timed_out_backfill_after_terminal_gap_subscribes_fresh() {
    check_failed_backfill(false, "timeout").await;
}

#[cfg(all(feature = "simulation", madsim))]
#[rstest]
#[case::ineligible("ineligible")]
#[case::http_error("http_error")]
#[case::page_limit("page_limit")]
#[case::blank_cursor("blank_cursor")]
#[case::repeated_cursor("repeated_cursor")]
#[case::out_of_order("out_of_order")]
#[case::symbol_mismatch("symbol_mismatch")]
#[case::timeout("timeout")]
#[madsim::test]
async fn test_failed_backfill_after_retry_budget_resumes_cursor(#[case] failure: &str) {
    check_failed_backfill(true, failure).await;
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_replay_retry_preserves_accepted_catalog_bound() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (catalog, catalog_addr) = bind_peer(CATALOG_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, Some(&catalog_addr));
    let cataloged_at = Timestamp::from_second(now().to_datetime_utc().as_second() - 120).unwrap();
    let mut first_item = stream_item("first", Some("1-0:0"), false);
    first_item["timestamp"]["catalogedAt"] = Value::Null;
    let mut replayed = stream_item("replayed", Some("2-0:0"), true);
    replayed["timestamp"]["catalogedAt"] = json!(cataloged_at);

    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();
    let mut first = accept(&listener).await;
    assert_subscribe(&mut first, "NBAY").await;
    acknowledge(&mut first, "NBAY").await;
    let observed_at = now();
    send(&mut first, first_item.clone()).await;
    assert_news(&mut events, first_item, observed_at).await;
    within(first.close(None)).await.unwrap();

    let mut second = accept(&listener).await;
    assert_resume(&mut second, "1-0:0").await;
    acknowledge(&mut second, "NBAY").await;
    let observed_at = now();
    send(&mut second, replayed.clone()).await;
    assert_news(&mut events, replayed.clone(), observed_at).await;
    within(second.close(None)).await.unwrap();

    let mut third = accept(&listener).await;
    assert_resume(&mut third, "1-0:0").await;
    acknowledge(&mut third, "NBAY").await;
    replayed["timestamp"]["catalogedAt"] = Value::Null;
    send(&mut third, replayed).await;
    send(
        &mut third,
        json!({"type": "replay_complete", "complete": true}),
    )
    .await;
    within(third.close(None)).await.unwrap();

    let mut fourth = accept(&listener).await;
    assert_resume(&mut fourth, "2-0:0").await;
    acknowledge(&mut fourth, "NBAY").await;
    send(
        &mut fourth,
        json!({
            "type": "replay_complete", "complete": false, "error": "replay_gap",
        }),
    )
    .await;
    let (connection, query) = catalog_request(&catalog).await;
    assert_eq!(query["from"], cataloged_at.to_string());
    send_catalog_page(
        connection,
        json!({
            "articles": [],
            "retrieval": {"completion": "complete", "retryable": false},
            "pagination": {"limit": 100, "hasMore": false, "cursor": "catalog"},
            "window": {"from": cataloged_at, "to": query["to"]},
        }),
    )
    .await;

    let mut fifth = accept(&listener).await;
    assert_subscribe(&mut fifth, "NBAY").await;
    assert!(events.try_recv().is_err());
    within(client.disconnect()).await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_terminal_replay_without_catalog_bound_resubscribes() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (catalog, catalog_addr) = bind_peer(CATALOG_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, Some(&catalog_addr));
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();

    let mut first = accept(&listener).await;
    assert_subscribe(&mut first, "NBAY").await;
    acknowledge(&mut first, "NBAY").await;
    let mut item = stream_item("missing-catalog-time", Some("1-0:0"), false);
    item["timestamp"]["catalogedAt"] = Value::Null;
    let from = now();
    send(&mut first, item.clone()).await;
    assert_news(&mut events, item, from).await;
    within(first.close(None)).await.unwrap();

    let mut second = accept(&listener).await;
    assert_resume(&mut second, "1-0:0").await;
    acknowledge(&mut second, "NBAY").await;
    send(
        &mut second,
        json!({
            "type": "replay_complete", "complete": false, "error": "replay_gap"
        }),
    )
    .await;

    let mut third = accept(&listener).await;
    assert_subscribe(&mut third, "NBAY").await;
    assert!(catalog.accept().now_or_never().is_none());
    send(
        &mut third,
        stream_item("unacknowledged", Some("2-0:0"), false),
    )
    .await;
    acknowledge(&mut third, "NBAY").await;
    let live = stream_item("live", Some("3-0:0"), false);
    let from = now();
    send(&mut third, live.clone()).await;
    assert_news(&mut events, live, from).await;
    within(client.disconnect()).await.unwrap();
}

#[cfg(all(feature = "simulation", madsim))]
#[rstest]
fn test_drop_before_first_item_backfills_from_acknowledgement() {
    run_scoped_simulation(async {
        let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
        let (catalog, catalog_addr) = bind_peer(CATALOG_PEER_PORT).await;
        let (mut client, mut events) = create_client(&stream_addr, Some(&catalog_addr));
        client.connect().await.unwrap();
        client.subscribe(subscribe("NBAY")).unwrap();

        let mut first = accept(&listener).await;
        assert_subscribe(&mut first, "NBAY").await;

        // Acknowledge early in a second so the client receives it within the same whole second
        let subsec = now().as_u64() % 1_000_000_000;
        time::sleep(Duration::from_nanos(1_100_000_000 - subsec)).await;
        let from = Timestamp::from_second(now().to_datetime_utc().as_second()).unwrap();
        acknowledge(&mut first, "NBAY").await;
        time::sleep(Duration::from_secs(40)).await;
        within(first.close(None)).await.unwrap();

        let (connection, query) = catalog_request(&catalog).await;
        let late = catalog_row("late-discovery", from, 1);
        let observed_at = now();
        send_catalog_page(
            connection,
            catalog_page(
                std::slice::from_ref(&late),
                false,
                "catalog",
                from,
                &query["to"],
            ),
        )
        .await;
        assert_news(&mut events, late, observed_at).await;
        let mut second = accept(&listener).await;
        assert_subscribe(&mut second, "NBAY").await;

        assert_eq!(query["from"], from.to_string());
        assert!(events.try_recv().is_err());
        within(client.disconnect()).await.unwrap();
    });
}

#[cfg(all(feature = "simulation", madsim))]
#[rstest]
fn test_catalog_backfill_skips_request_quota() {
    run_scoped_simulation(async {
        let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
        let (catalog, catalog_addr) = bind_peer(CATALOG_PEER_PORT).await;
        let (mut client, mut events) =
            create_paced_client(&stream_addr, Some(&catalog_addr), Some(1));
        client.connect().await.unwrap();
        client.subscribe(subscribe("NBAY")).unwrap();

        let mut first = accept(&listener).await;
        assert_subscribe(&mut first, "NBAY").await;
        acknowledge(&mut first, "NBAY").await;
        time::sleep(Duration::from_secs(40)).await;
        within(first.close(None)).await.unwrap();

        let (connection, query) = catalog_request(&catalog).await;
        let started = time::Instant::now();
        let from: Timestamp = query["from"].parse().unwrap();
        let to = query["to"].clone();
        let late = catalog_row("late-discovery", from, 1);
        let observed_at = now();
        send_catalog_page(
            connection,
            catalog_page(std::slice::from_ref(&late), true, "catalog-1", from, &to),
        )
        .await;
        let (connection, page_query) = catalog_request(&catalog).await;
        let elapsed = started.elapsed();
        send_catalog_page(connection, catalog_page(&[], false, "catalog-2", from, &to)).await;
        assert_news(&mut events, late, observed_at).await;
        let mut second = accept(&listener).await;
        assert_subscribe(&mut second, "NBAY").await;

        assert_eq!(page_query["cursor"], "catalog-1");
        // A paced second page would wait one second for quota
        assert!(
            elapsed < Duration::from_secs(1),
            "second page after {elapsed:?}"
        );
        assert!(events.try_recv().is_err());
        within(client.disconnect()).await.unwrap();
    });
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_factory_stream_cancels_incomplete_upgrade_on_disconnect() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, _events) = create_client(&stream_addr, None);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();
    let (mut stalled, _) = within(listener.accept()).await.unwrap();
    let mut first = [0];
    within(stalled.read_exact(&mut first)).await.unwrap();
    assert_eq!(first, *b"G");

    within(client.disconnect()).await.unwrap();
    let mut request = Vec::new();
    within(stalled.read_to_end(&mut request)).await.unwrap();
    assert!(request.ends_with(b"\r\n\r\n"));

    client.connect().await.unwrap();
    client.subscribe(subscribe("OSPY")).unwrap();
    let mut peer = accept(&listener).await;
    assert_subscribe(&mut peer, "OSPY").await;
    within(client.disconnect()).await.unwrap();
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_factory_stream_reconnects_after_missing_acknowledgement() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    client.connect().await.unwrap();
    let subscribed_at = time::Instant::now();
    client.subscribe(subscribe("NBAY")).unwrap();

    let mut first = accept(&listener).await;
    assert_subscribe(&mut first, "NBAY").await;

    let mut second = accept(&listener).await;
    let elapsed = subscribed_at.elapsed();
    assert_subscribe(&mut second, "NBAY").await;
    acknowledge(&mut second, "NBAY").await;
    let article: Value = serde_json::from_str(ARTICLE).unwrap();
    let from = now();
    send(&mut second, article.clone()).await;
    assert_news(&mut events, article, from).await;

    assert!(
        elapsed >= Duration::from_secs(5),
        "reconnected after {elapsed:?}"
    );
    within(client.disconnect()).await.unwrap();
}

#[cfg(all(feature = "simulation", madsim))]
#[madsim::test]
async fn test_connection_limit_close_delays_reconnect() {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, _events) = create_client(&stream_addr, None);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();

    let mut first = accept(&listener).await;
    assert_subscribe(&mut first, "NBAY").await;
    let closed_at = time::Instant::now();

    let frame = CloseFrame {
        code: CloseCode::Policy,
        reason: "connection limit".into(),
    };

    within(first.close(Some(frame))).await.unwrap();
    let mut second = accept(&listener).await;
    let elapsed = closed_at.elapsed();
    assert_subscribe(&mut second, "NBAY").await;

    assert!(
        elapsed >= Duration::from_secs(30),
        "reconnected after {elapsed:?}"
    );
    within(client.disconnect()).await.unwrap();
}

#[rstest]
#[case::upgrade_401(401)]
#[case::upgrade_403(403)]
#[case::close_4001(4001)]
#[case::close_4003(4003)]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_factory_stream_stops_after_auth_failure(#[case] code: u16) {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, _events) = create_client(&stream_addr, None);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();

    if code < 1000 {
        let (stream, _) = within(listener.accept()).await.unwrap();

        let reject = |_request: &Request, _response: Response| {
            let mut response =
                tokio_tungstenite::tungstenite::handshake::server::ErrorResponse::new(None);
            *response.status_mut() = StatusCode::from_u16(code).unwrap();
            Err(response)
        };

        assert!(within(accept_hdr_async(stream, reject)).await.is_err());
    } else {
        let mut peer = accept(&listener).await;
        assert_subscribe(&mut peer, "NBAY").await;

        let frame = CloseFrame {
            code: CloseCode::from(code),
            reason: "denied".into(),
        };

        within(peer.close(Some(frame))).await.unwrap();
    }

    assert_stream_stopped(&mut *client, &listener).await;
}

#[rstest]
#[case::before_acknowledgement(false, 4001)]
#[case::after_acknowledgement(true, 4003)]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_replay_preserves_terminal_auth_close(#[case] acknowledged: bool, #[case] code: u16) {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, None);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();

    let mut first = accept(&listener).await;
    assert_subscribe(&mut first, "NBAY").await;
    acknowledge(&mut first, "NBAY").await;
    let item = stream_item("first", Some("1-0:0"), false);
    let from = now();
    send(&mut first, item.clone()).await;
    assert_news(&mut events, item, from).await;
    within(first.close(None)).await.unwrap();

    let mut second = accept(&listener).await;
    assert_resume(&mut second, "1-0:0").await;
    if acknowledged {
        acknowledge(&mut second, "NBAY").await;
    }

    send(&mut second, json!({"type": "error", "message": "denied"})).await;
    within(second.close(Some(CloseFrame {
        code: CloseCode::from(code),
        reason: "denied".into(),
    })))
    .await
    .unwrap();

    assert_stream_stopped(&mut *client, &listener).await;
}

async fn assert_stream_stopped(client: &mut dyn DataClient, listener: &TcpListener) {
    let mut error = None;
    wait_until_async(
        || {
            error = client.subscribe(subscribe("NBAY")).err();
            std::future::ready(error.is_some())
        },
        DEADLINE,
    )
    .await;

    assert_eq!(
        error.unwrap().to_string(),
        "GridNews stream stopped, reconnect the client"
    );
    assert!(listener.accept().now_or_never().is_none());
    within(client.disconnect()).await.unwrap();
}

// Drives one backfill failure after a terminal replay error, or after spending the retry budget
async fn check_failed_backfill(budget: bool, failure: &str) {
    let (listener, stream_addr) = bind_peer(STREAM_PEER_PORT).await;
    let (catalog, catalog_addr) = bind_peer(CATALOG_PEER_PORT).await;
    let (mut client, mut events) = create_client(&stream_addr, Some(&catalog_addr));
    let from = catalog_start();
    let cataloged_at = (failure != "ineligible").then_some(from);
    client.connect().await.unwrap();
    client.subscribe(subscribe("NBAY")).unwrap();
    establish_cursor(&listener, &mut events, "1-0:0", cataloged_at).await;
    if budget {
        exhaust_replay_budget(&listener).await;
    } else {
        let mut second = accept(&listener).await;
        assert_resume(&mut second, "1-0:0").await;
        acknowledge(&mut second, "NBAY").await;
        send(&mut second, replay_error("replay_gap")).await;
    }

    let _stalled = fail_catalog(&catalog, failure, from).await;
    let mut next = accept(&listener).await;
    if budget {
        assert_resume(&mut next, "1-0:0").await;
    } else {
        assert_subscribe(&mut next, "NBAY").await;
    }

    assert!(catalog.accept().now_or_never().is_none());
    assert!(events.try_recv().is_err());
    within(client.disconnect()).await.unwrap();
}

// Returns the unanswered connection for a timeout so the request stays open
async fn fail_catalog(catalog: &TcpListener, failure: &str, from: Timestamp) -> Option<TcpStream> {
    if failure == "ineligible" {
        return None;
    }

    let (connection, query) = catalog_request(catalog).await;
    let to = &query["to"];

    let pages = match failure {
        "http_error" => {
            send_catalog_response(connection, "400 Bad Request", "").await;
            return None;
        }
        "timeout" => return Some(connection),
        "page_limit" => (1..=5)
            .map(|page| {
                let row = catalog_row(&format!("page-{page}"), from, page);
                catalog_page(&[row], true, &format!("catalog-{page}"), from, to)
            })
            .collect(),
        "blank_cursor" => vec![catalog_page(
            &[catalog_row("first-page", from, 1)],
            true,
            " ",
            from,
            to,
        )],
        "repeated_cursor" => vec![
            catalog_page(
                &[catalog_row("first-page", from, 1)],
                true,
                "catalog-1",
                from,
                to,
            ),
            catalog_page(
                &[catalog_row("second-page", from, 2)],
                true,
                "catalog-1",
                from,
                to,
            ),
        ],
        "out_of_order" => vec![catalog_page(
            &[
                catalog_row("later", from, 2),
                catalog_row("earlier", from, 1),
            ],
            false,
            "catalog",
            from,
            to,
        )],
        "symbol_mismatch" => {
            let mut row = catalog_row("other-symbol", from, 1);
            row["symbols"] = json!(["OSPY"]);
            vec![catalog_page(&[row], false, "catalog", from, to)]
        }
        _ => unreachable!(),
    };

    let mut pages = pages.into_iter();
    send_catalog_page(connection, pages.next().unwrap()).await;

    for page in pages {
        let (connection, _) = catalog_request(catalog).await;
        send_catalog_page(connection, page).await;
    }

    None
}

// Each rate-limited resume holds the client for 10 s, so three spend the 30 s retry budget
async fn exhaust_replay_budget(listener: &TcpListener) {
    for _ in 0..3 {
        let mut peer = accept(listener).await;
        assert_resume(&mut peer, "1-0:0").await;
        acknowledge(&mut peer, "NBAY").await;
        send(&mut peer, replay_error("replay_rate_limited")).await;
        assert_closed(&mut peer).await;
    }
}

async fn establish_cursor(
    listener: &TcpListener,
    events: &mut UnboundedReceiver<DataEvent>,
    sequence: &str,
    cataloged_at: Option<Timestamp>,
) {
    let mut item = stream_item("first", Some(sequence), false);
    item["timestamp"]["catalogedAt"] = json!(cataloged_at);
    let mut peer = accept(listener).await;
    assert_subscribe(&mut peer, "NBAY").await;
    acknowledge(&mut peer, "NBAY").await;
    let from = now();
    send(&mut peer, item.clone()).await;
    assert_news(events, item, from).await;
    within(peer.close(None)).await.unwrap();
}

fn create_client(
    stream_addr: &str,
    catalog_addr: Option<&str>,
) -> (Box<dyn DataClient>, UnboundedReceiver<DataEvent>) {
    create_paced_client(stream_addr, catalog_addr, None)
}

fn create_paced_client(
    stream_addr: &str,
    catalog_addr: Option<&str>,
    max_requests_per_second: Option<u32>,
) -> (Box<dyn DataClient>, UnboundedReceiver<DataEvent>) {
    let (sender, events) = unbounded_channel();
    set_data_event_sender(sender);

    let config = GridNewsDataClientConfig::builder()
        .api_key(SecretString::from(TEST_KEY))
        .maybe_base_url_http(catalog_addr.map(|addr| format!("http://{addr}")))
        .base_url_ws(format!("ws://{stream_addr}"))
        .maybe_max_requests_per_second(max_requests_per_second)
        .build();

    let cache = CacheView::new(Rc::new(RefCell::new(Cache::default())));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let client = GridNewsDataClientFactory
        .create(CLIENT_NAME, &config, cache, clock)
        .unwrap();
    assert_eq!(client.client_id(), ClientId::new(CLIENT_NAME));
    assert_eq!(client.venue(), None);
    assert!(!client.allows_implicit_default_routing());
    (client, events)
}

fn subscribe(symbol: &str) -> SubscribeCustomData {
    let params: Params = serde_json::from_value(json!({"symbol": symbol})).unwrap();

    SubscribeCustomData::new(
        Some(ClientId::new(CLIENT_NAME)),
        None,
        data_type(),
        UUID4::new(),
        now(),
        None,
        Some(params),
    )
}

fn unsubscribe() -> UnsubscribeCustomData {
    UnsubscribeCustomData::new(
        Some(ClientId::new(CLIENT_NAME)),
        None,
        data_type(),
        UUID4::new(),
        now(),
        None,
        None,
    )
}

fn data_type() -> DataType {
    DataType::new(GridNewsEvent::type_name_static(), None, None)
}

async fn bind_peer(simulation_port: u16) -> (TcpListener, String) {
    #[cfg(all(feature = "simulation", madsim))]
    {
        let addr = format!("127.0.0.1:{simulation_port}");
        let listener = TcpListener::bind(addr.as_str()).await.unwrap();
        (listener, addr)
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    {
        let _ = simulation_port;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        (listener, addr)
    }
}

async fn accept(listener: &TcpListener) -> WebSocketStream<TcpStream> {
    let (stream, _) = within(listener.accept()).await.unwrap();
    upgrade(stream).await
}

async fn upgrade(stream: TcpStream) -> WebSocketStream<TcpStream> {
    let callback = |request: &Request, response: Response| {
        assert_eq!(request.uri().path_and_query().unwrap().as_str(), "/");
        assert_eq!(request.headers()["X-API-Key"], TEST_KEY);
        assert_eq!(
            request
                .headers()
                .get(USER_AGENT)
                .and_then(|value| value.to_str().ok()),
            Some(NAUTILUS_USER_AGENT),
        );
        Ok(response)
    };

    within(accept_hdr_async(stream, callback)).await.unwrap()
}

async fn assert_subscribe(peer: &mut WebSocketStream<TcpStream>, symbol: &str) {
    let message = receive(peer).await;
    assert_eq!(
        message,
        json!({"type": "subscribe", "filter": {"symbols": [symbol]}})
    );
}

async fn assert_resume(peer: &mut WebSocketStream<TcpStream>, sequence: &str) {
    assert_eq!(
        receive(peer).await,
        json!({"type": "subscribe", "filter": {"symbols": ["NBAY"]}, "since": sequence}),
    );
}

async fn assert_closed(peer: &mut WebSocketStream<TcpStream>) {
    let closed = within(peer.next()).await;
    assert!(
        matches!(closed, None | Some(Ok(Message::Close(_)) | Err(_))),
        "expected a closed connection, received {closed:?}",
    );
}

fn stream_item(id: &str, sequence: Option<&str>, replay: bool) -> Value {
    let mut item: Value = serde_json::from_str(ARTICLE).unwrap();
    item["id"] = json!(id);
    item["stream"] = json!({
        "sequence": sequence, "replayAvailable": sequence.is_some(), "replay": replay,
    });
    item
}

fn replay_error(error: &str) -> Value {
    json!({"type": "replay_complete", "complete": false, "error": error})
}

fn catalog_start() -> Timestamp {
    Timestamp::from_second(now().to_datetime_utc().as_second() - 120).unwrap()
}

fn catalog_row(id: &str, from: Timestamp, offset_secs: u64) -> Value {
    let mut row = stream_item(id, None, false);
    row["timestamp"]["catalogedAt"] =
        json!(from.checked_add(Duration::from_secs(offset_secs)).unwrap());
    row
}

fn catalog_page(rows: &[Value], has_more: bool, cursor: &str, from: Timestamp, to: &str) -> Value {
    json!({
        "articles": rows,
        "retrieval": {"completion": "complete", "retryable": false},
        "pagination": {"limit": 100, "hasMore": has_more, "cursor": cursor},
        "window": {"from": from, "to": to},
    })
}

async fn catalog_request(
    listener: &TcpListener,
) -> (TcpStream, std::collections::BTreeMap<String, String>) {
    let (mut stream, _) = within(listener.accept()).await.unwrap();
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        bytes.push(within(stream.read_u8()).await.unwrap());
    }

    let request = String::from_utf8(bytes).unwrap();
    let mut lines = request.lines();
    let target = lines.next().unwrap().split_whitespace().nth(1).unwrap();
    let url = Url::parse(&format!("http://localhost{target}")).unwrap();
    let headers: Vec<_> = lines.collect();
    assert_eq!(url.path(), "/api/query/cataloged");
    assert!(headers.contains(&format!("x-api-key: {TEST_KEY}").as_str()));
    assert!(headers.contains(&format!("user-agent: {NAUTILUS_USER_AGENT}").as_str()));
    (stream, url.query_pairs().into_owned().collect())
}

async fn send_catalog_page(stream: TcpStream, body: Value) {
    let body = json!({"status": "success", "data": body}).to_string();
    send_catalog_response(stream, "200 OK", &body).await;
}

async fn send_catalog_response(mut stream: TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    within(stream.write_all(response.as_bytes())).await.unwrap();
    within(stream.flush()).await.unwrap();
}

async fn acknowledge(peer: &mut WebSocketStream<TcpStream>, symbol: &str) {
    send(
        peer,
        json!({"type": "subscribed", "filter": {"symbols": [symbol]}, "delay": 0}),
    )
    .await;
}

async fn barrier(peer: &mut WebSocketStream<TcpStream>) {
    let payload = b"barrier".as_slice();
    within(peer.send(Message::Ping(payload.into())))
        .await
        .unwrap();
    let reply = within(peer.next()).await.unwrap().unwrap();
    assert_eq!(reply, Message::Pong(payload.into()));
}

async fn send(peer: &mut WebSocketStream<TcpStream>, value: Value) {
    send_text(peer, &value.to_string()).await;
}

async fn send_text(peer: &mut WebSocketStream<TcpStream>, text: &str) {
    let message = Message::Text(text.into());
    within(peer.send(message)).await.unwrap();
}

async fn receive(peer: &mut WebSocketStream<TcpStream>) -> Value {
    let reply = within(peer.next()).await.unwrap().unwrap();

    let Message::Text(text) = reply else {
        panic!("Expected GridNews control message, received {reply:?}");
    };

    serde_json::from_str(text.as_ref()).unwrap()
}

async fn assert_news(events: &mut UnboundedReceiver<DataEvent>, fixture: Value, from: UnixNanos) {
    let event = within(events.recv()).await.unwrap();

    let DataEvent::Data(Data::Custom(data)) = event else {
        panic!("Expected GridNews custom data, received {event:?}");
    };

    let event = data.data.as_any().downcast_ref::<GridNewsEvent>().unwrap();
    let item: GridNewsItem = serde_json::from_value(fixture).unwrap();
    let expected = item.into_event(event.ts_init).unwrap();
    assert_eq!(data.data_type, data_type());
    assert!((from..=now()).contains(&event.ts_init));
    assert_eq!(*event, expected);
}

// Earlier runs in the process can leave the global realtime clock ahead of simulated time
#[cfg(all(feature = "simulation", madsim))]
fn run_scoped_simulation(future: impl Future<Output = ()>) {
    let runtime = madsim::runtime::Runtime::new();
    nautilus_core::time::block_on_simulation(&runtime, future);
}

fn now() -> UnixNanos {
    get_atomic_clock_realtime().get_time_ns()
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    time::timeout(DEADLINE, future).await.unwrap()
}
