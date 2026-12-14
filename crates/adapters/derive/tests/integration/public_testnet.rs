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

//! Non-mutating live validation against the Derive v3 public API.

use std::time::Duration;

use nautilus_common::providers::InstrumentProvider;
use nautilus_core::{UnixNanos, time::get_atomic_clock_realtime};
use nautilus_derive::{
    common::{
        consts::REST_URL_TESTNET, enums::DeriveEnvironment, parse::parse_derive_instrument_any,
        urls,
    },
    http::DeriveHttpClient,
    providers::DeriveInstrumentProvider,
    websocket::{
        DeriveWebSocketClient, DeriveWsMessage, parse_candle_record,
        parse_funding_rate_history_record, parse_index_price, parse_mark_price,
        parse_orderbook_deltas, parse_orderbook_depth, parse_orderbook_msg, parse_ticker_msg,
        parse_ticker_quote, parse_ticker_quote_from_rest,
    },
};
use nautilus_model::{
    data::BarType,
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
    types::Price,
};
use nautilus_network::websocket::TransportBackend;
use rstest::rstest;

#[rstest]
#[case::testnet(DeriveEnvironment::Testnet, "ETH-PERP")]
#[case::mainnet(DeriveEnvironment::Mainnet, "ETH-PERP")]
#[case::testnet_rwa(DeriveEnvironment::Testnet, "NVDA-PERP")]
#[tokio::test]
#[ignore = "requires Derive public network access; mainnet requires an isolated NZ route"]
async fn test_public_v3_book_snapshots(
    #[case] environment: DeriveEnvironment,
    #[case] instrument_name: &str,
) {
    let http = DeriveHttpClient::new(urls::rest_url(environment), Some(15), None, None).unwrap();
    let definition = http.get_instrument(instrument_name).await.unwrap();
    let instrument = parse_derive_instrument_any(&definition, UnixNanos::from(1))
        .unwrap()
        .unwrap();
    let mut ws_client =
        DeriveWebSocketClient::new(None, environment, TransportBackend::default(), None);
    ws_client.connect().await.unwrap();
    let mut events = ws_client.take_event_receiver().unwrap();
    let validation = async {
        ws_client
            .subscribe_orderbook(instrument_name, "1", "10")
            .await
            .unwrap();

        let payload = loop {
            match events.recv().await.unwrap() {
                DeriveWsMessage::Subscription(payload)
                | DeriveWsMessage::BookSubscription { payload, .. } => break payload,
                _ => {}
            }
        };

        let msg = parse_orderbook_msg(&payload).unwrap();
        let deltas = parse_orderbook_deltas(
            &msg,
            instrument.price_precision(),
            instrument.size_precision(),
            UnixNanos::from(2),
        )
        .unwrap();
        let depth = parse_orderbook_depth(
            &msg,
            instrument.price_precision(),
            instrument.size_precision(),
            UnixNanos::from(2),
        )
        .unwrap();
        assert_eq!(
            msg.channel.as_str(),
            format!("orderbook.{instrument_name}.1.10")
        );
        assert_eq!(deltas.instrument_id, instrument.id());
        assert_eq!(depth.instrument_id, instrument.id());
        assert_eq!(deltas.sequence, depth.sequence);
        assert_eq!(deltas.ts_event, depth.ts_event);
        assert_eq!(deltas.ts_init, depth.ts_init);
        assert_eq!(deltas.deltas.len(), 1 + depth.bids.len() + depth.asks.len());

        for (delta, level) in deltas
            .deltas
            .iter()
            .skip(1)
            .zip(depth.bids.iter().chain(&depth.asks))
        {
            assert_eq!(delta.order.price, level.price);
            assert_eq!(delta.order.size, level.size);
            assert_eq!(delta.order.side, level.side);
            assert_eq!(level.price.precision, instrument.price_precision());
            assert_eq!(level.size.precision, instrument.size_precision());
        }

        ws_client
            .unsubscribe_orderbook(instrument_name, "1", "10")
            .await
            .unwrap();
        println!(
            "Derive {environment:?} {instrument_name}: decoded book deltas and depth, then unsubscribed"
        );
    };

    let result = tokio::time::timeout(Duration::from_secs(30), validation).await;
    tokio::time::timeout(Duration::from_secs(5), ws_client.disconnect())
        .await
        .expect("book validation shutdown exceeds five seconds")
        .unwrap();
    result.expect("book validation exceeds 30 seconds");
}

#[tokio::test]
#[ignore = "requires Derive public testnet network access"]
async fn test_public_v3_rwa_discovery() {
    let http = DeriveHttpClient::new(REST_URL_TESTNET, Some(15), None, None).unwrap();
    let mut provider = DeriveInstrumentProvider::new(http, vec!["NVDA".to_string()]);
    tokio::time::timeout(Duration::from_secs(30), provider.load_all(None))
        .await
        .expect("RWA discovery exceeds 30 seconds")
        .unwrap();

    let perp_id = InstrumentId::from("NVDA-PERP.DERIVE");
    let now = get_atomic_clock_realtime().get_time_ns();
    assert!(matches!(
        provider.store().find(&perp_id),
        Some(InstrumentAny::CryptoPerpetual(_))
    ));
    assert!(provider.store().list_all().iter().any(|instrument| {
        matches!(instrument, InstrumentAny::CryptoOption(option)
            if option.underlying.code.as_str() == "NVDA" && option.expiration_ns > now)
    }));
}

#[tokio::test]
#[ignore = "requires Derive public testnet network access"]
async fn test_public_v3_discovery_and_market_data() {
    let validation = async {
        let http = DeriveHttpClient::new(REST_URL_TESTNET, Some(15), None, None).unwrap();
        let mut provider =
            DeriveInstrumentProvider::with_expired(http.clone(), vec!["ETH".to_string()], true);
        provider.load_all(None).await.unwrap();
        let perp_id = InstrumentId::from("ETH-PERP.DERIVE");
        let spot_id = InstrumentId::from("ETH-USDC.DERIVE");
        let perp = provider.store().find(&perp_id).unwrap();
        let spot = provider.store().find(&spot_id).unwrap();
        assert!(matches!(perp, InstrumentAny::CryptoPerpetual(_)));
        assert!(matches!(spot, InstrumentAny::CurrencyPair(_)));

        let option = provider
            .store()
            .list_all()
            .into_iter()
            .find(|instrument| {
                matches!(instrument, InstrumentAny::CryptoOption(_))
                    && instrument.info().unwrap().get("is_active")
                        == Some(&serde_json::Value::Bool(true))
            })
            .unwrap();

        let option_name = option.id().symbol.to_string();
        let definition = http.get_instrument(&option_name).await.unwrap();
        assert_eq!(definition.instrument_name.as_str(), option_name);
        assert_eq!(
            definition.base_asset_address.as_str(),
            option
                .info()
                .unwrap()
                .get_str("base_asset_address")
                .unwrap()
        );
        assert_eq!(
            definition.base_asset_sub_id.as_str(),
            option.info().unwrap().get_str("base_asset_sub_id").unwrap()
        );

        let ticker = http.get_ticker("ETH-PERP").await.unwrap();
        let quote = parse_ticker_quote_from_rest(
            &ticker,
            perp.price_precision(),
            perp.size_precision(),
            UnixNanos::from(1),
        )
        .unwrap();
        assert_eq!(quote.instrument_id, perp_id);
        assert_eq!(quote.bid_price.as_decimal(), ticker.best_bid_price);
        assert_eq!(quote.ask_price.as_decimal(), ticker.best_ask_price);
        assert_eq!(quote.bid_size.as_decimal(), ticker.best_bid_amount);
        assert_eq!(quote.ask_size.as_decimal(), ticker.best_ask_amount);
        assert_eq!(
            quote.ts_event,
            UnixNanos::from(ticker.timestamp as u64 * 1_000_000)
        );
        assert!(ticker.funding_rate.is_some());
        assert!(ticker.stats.is_some());
        let option_ticker = http.get_ticker(&option_name).await.unwrap();
        assert!(option_ticker.option_pricing.is_some());
        let spot_ticker = http.get_ticker("ETH-USDC").await.unwrap();
        assert_eq!(spot_ticker.funding_rate, None);
        assert!(spot_ticker.option_pricing.is_none());

        let end_ms = (get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000) as i64;
        let trades = http
            .get_trade_history("ETH-PERP", Some(end_ms - 86_400_000), Some(end_ms), 1, 10)
            .await
            .unwrap();
        let funding = http
            .get_funding_rate_history(
                "ETH-PERP",
                Some(end_ms - 86_400_000),
                Some(end_ms),
                Some(3600),
            )
            .await
            .unwrap();
        let candles = http
            .get_candles("ETH-PERP", end_ms / 1000 - 86_400, end_ms / 1000, 3600)
            .await
            .unwrap();
        assert!(!funding.funding_rate_history.is_empty());

        let mut ws = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        );

        ws.connect().await.unwrap();
        let mut events = ws.take_event_receiver().unwrap();
        ws.subscribe_ticker("ETH-PERP", "1000").await.unwrap();

        let payload = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let DeriveWsMessage::Subscription(payload) = events.recv().await.unwrap() {
                    break payload;
                }
            }
        })
        .await
        .unwrap();

        let ticker_msg = parse_ticker_msg(&payload).unwrap();
        let quote = parse_ticker_quote(
            &ticker_msg,
            perp.price_precision(),
            perp.size_precision(),
            UnixNanos::from(2),
        )
        .unwrap();
        assert_eq!(quote.instrument_id, perp_id);
        assert_eq!(
            quote.ts_event,
            UnixNanos::from(ticker_msg.data.timestamp() as u64 * 1_000_000)
        );
        ws.disconnect().await.unwrap();
        println!(
            "Derive public testnet: {} instruments; REST perp/option/spot tickers; {} trades, {} funding samples, {} candles; WS slim ticker parsed",
            provider.store().count(),
            trades.trades.len(),
            funding.funding_rate_history.len(),
            candles.len()
        );
    };

    tokio::time::timeout(Duration::from_secs(90), validation)
        .await
        .expect("public testnet validation exceeds 90 seconds");
}

#[tokio::test]
#[ignore = "requires Derive mainnet public network access through an authorized route"]
async fn test_public_mainnet_required_market_data_decimals() {
    let environment = DeriveEnvironment::Mainnet;
    let http = DeriveHttpClient::new(urls::rest_url(environment), Some(15), None, None).unwrap();
    let definition = http.get_instrument("ETH-PERP").await.unwrap();
    let instrument = parse_derive_instrument_any(&definition, UnixNanos::from(1))
        .unwrap()
        .unwrap();
    let id = InstrumentId::from("ETH-PERP.DERIVE");
    assert_eq!(instrument.id(), id);
    let ts_init = UnixNanos::from(123);
    let end_ms = (get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000) as i64;
    let candles = http
        .get_candles("ETH-PERP", end_ms / 1000 - 86_400, end_ms / 1000, 3600)
        .await
        .unwrap();
    assert!(!candles.is_empty());
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-HOUR-LAST-EXTERNAL");

    for candle in &candles {
        let bar = parse_candle_record(
            candle,
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            ts_init,
        )
        .unwrap();
        assert_eq!(bar.bar_type, bar_type);
        assert_eq!(bar.open.as_decimal(), candle.open_price);
        assert_eq!(bar.high.as_decimal(), candle.high_price);
        assert_eq!(bar.low.as_decimal(), candle.low_price);
        assert_eq!(bar.close.as_decimal(), candle.close_price);
        assert_eq!(bar.volume.as_decimal(), candle.volume_contracts);
        assert_eq!(
            bar.ts_event.as_u64(),
            (candle.timestamp_bucket as u64 + 3600) * 1_000_000_000
        );
        assert_eq!(bar.ts_init, ts_init);
    }

    let funding = http
        .get_funding_rate_history(
            "ETH-PERP",
            Some(end_ms - 86_400_000),
            Some(end_ms),
            Some(3600),
        )
        .await
        .unwrap();
    assert!(!funding.funding_rate_history.is_empty());

    for record in &funding.funding_rate_history {
        let update = parse_funding_rate_history_record(record, id, None, ts_init).unwrap();
        assert_eq!(update.instrument_id, id);
        assert_eq!(update.rate, record.funding_rate);
        assert_eq!(
            update.ts_event.as_u64(),
            record.timestamp as u64 * 1_000_000
        );
        assert_eq!(update.ts_init, ts_init);
    }

    let mut ws_client =
        DeriveWebSocketClient::new(None, environment, TransportBackend::default(), None);
    ws_client.connect().await.unwrap();
    let mut events = ws_client.take_event_receiver().unwrap();
    let validation = async {
        ws_client
            .subscribe_ticker("ETH-PERP", "1000")
            .await
            .unwrap();

        let payload = loop {
            if let DeriveWsMessage::Subscription(payload) = events.recv().await.unwrap() {
                break payload;
            }
        };

        let ticker = parse_ticker_msg(&payload).unwrap();
        let mark = parse_mark_price(&ticker, instrument.price_precision(), ts_init)
            .unwrap()
            .unwrap();
        let index = parse_index_price(&ticker, instrument.price_precision(), ts_init)
            .unwrap()
            .unwrap();
        assert_eq!(mark.instrument_id, id);
        assert_eq!(index.instrument_id, id);
        assert_eq!(
            mark.value,
            Price::from_decimal_dp(ticker.data.mark_price(), instrument.price_precision()).unwrap()
        );
        assert_eq!(
            index.value,
            Price::from_decimal_dp(ticker.data.index_price(), instrument.price_precision())
                .unwrap()
        );
        assert_eq!(
            mark.ts_event.as_u64(),
            ticker.data.timestamp() as u64 * 1_000_000
        );
        assert_eq!(index.ts_event, mark.ts_event);
        assert_eq!(mark.ts_init, ts_init);
        assert_eq!(index.ts_init, ts_init);
        ws_client
            .unsubscribe_ticker("ETH-PERP", "1000")
            .await
            .unwrap();
    };

    let result = tokio::time::timeout(Duration::from_secs(30), validation).await;
    tokio::time::timeout(Duration::from_secs(5), ws_client.disconnect())
        .await
        .unwrap()
        .unwrap();
    result.unwrap();
    println!(
        "Derive mainnet: ticker mark/index, {} candles, {} funding samples decoded and converted",
        candles.len(),
        funding.funding_rate_history.len()
    );
}
