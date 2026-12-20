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

//! Tardis data client for streaming replay or live data into the engine.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use futures_util::{SinkExt, StreamExt};
use nautilus_common::{
    clients::DataClient,
    live::{runner::get_data_event_sender, sender::EventSender},
    messages::{
        DataEvent,
        data::{
            subscribe::{SubscribeFundingRates, SubscribeIndexPrices, SubscribeMarkPrices},
            unsubscribe::{UnsubscribeFundingRates, UnsubscribeIndexPrices, UnsubscribeMarkPrices},
        },
    },
};
use nautilus_core::{consts::NAUTILUS_USER_AGENT, string::urlencoding};
use nautilus_live::task::TaskGroup;
use nautilus_model::{
    data::Data,
    identifiers::{ClientId, Venue},
};
use nautilus_network::url_origin;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        self,
        client::IntoClientRequest,
        http::{HeaderValue, header::USER_AGENT},
    },
};
use tokio_util::sync::CancellationToken;

use crate::{
    common::{
        consts::{
            WS_HEARTBEAT_INTERVAL_SECS, WS_INITIAL_RECONNECT_DELAY_SECS,
            WS_MAX_RECONNECT_DELAY_SECS,
        },
        enums::TardisDataType,
        urls::resolve_ws_base_url,
    },
    config::{BookSnapshotOutput, TardisDataClientConfig},
    http::TardisHttpClient,
    machine::{
        cache::DerivativeTickerCache,
        client::determine_instrument_info,
        is_unsupported_streaming_error,
        message::{WsMessage, decode_ws_message},
        parse::{
            parse_derivative_ticker_index_price, parse_derivative_ticker_mark_price,
            parse_tardis_ws_message_data, parse_tardis_ws_message_funding_rate,
        },
        types::{TardisInstrumentKey, TardisInstrumentMiniInfo},
        validate_stream_options,
    },
};

/// Tardis data client for streaming replay or live data into the platform.
#[derive(Debug)]
pub struct TardisDataClient {
    client_id: ClientId,
    config: TardisDataClientConfig,
    stream_active: Arc<AtomicBool>,
    cancellation_token: CancellationToken,
    tasks: TaskGroup,
    data_sender: EventSender<DataEvent>,
}

impl TardisDataClient {
    // panics-doc-ok (transitive via get_data_event_sender)
    /// Creates a new [`TardisDataClient`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if configured replay or stream selections contain duplicates.
    ///
    /// # Panics
    ///
    /// Panics if the data event sender is not initialized on this thread.
    pub fn new(client_id: ClientId, config: TardisDataClientConfig) -> anyhow::Result<Self> {
        config.validate()?;

        let data_sender = get_data_event_sender();

        let tasks = TaskGroup::new();

        Ok(Self {
            client_id,
            config,
            stream_active: Arc::new(AtomicBool::new(false)),
            cancellation_token: tasks.cancellation_token(),
            tasks,
            data_sender,
        })
    }

    /// Returns `true` if the client is configured for live streaming mode.
    fn is_stream_mode(&self) -> bool {
        self.config.options.is_empty() && !self.config.stream_options.is_empty()
    }

    /// Builds the WebSocket URL for connecting to the Tardis Machine Server.
    ///
    /// Ensures `derivative_ticker` is included in the data types for each
    /// option set so that mark price, index price, and funding rate events
    /// are available without requiring manual configuration.
    fn build_ws_url(&self, base_url: &str) -> anyhow::Result<String> {
        let deriv = TardisDataType::DerivativeTicker.as_tardis_str();

        if self.is_stream_mode() {
            let mut options = self.config.stream_options.clone();
            for opt in &mut options {
                if !opt.data_types.iter().any(|dt| dt == deriv) {
                    opt.data_types.push(deriv.to_string());
                }
            }
            let options_json = serde_json::to_string(&options)?;
            Ok(format!(
                "{base_url}/ws-stream-normalized?options={}",
                urlencoding::encode(&options_json)
            ))
        } else {
            let mut options = self.config.options.clone();
            for opt in &mut options {
                if !opt.data_types.iter().any(|dt| dt == deriv) {
                    opt.data_types.push(deriv.to_string());
                }
            }
            let options_json = serde_json::to_string(&options)?;
            Ok(format!(
                "{base_url}/ws-replay-normalized?options={}",
                urlencoding::encode(&options_json)
            ))
        }
    }

    /// Spawns the WebSocket message processing loop using an already-connected
    /// stream. The initial handshake happens in `connect()` so callers get an
    /// error if the first connection fails. In stream mode the spawned task
    /// handles subsequent reconnections automatically.
    fn spawn_ws_task(
        &self,
        ws_stream: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        url: String,
        instrument_map: AHashMap<TardisInstrumentKey, Arc<TardisInstrumentMiniInfo>>,
        book_snapshot_output: BookSnapshotOutput,
        extract_bbo_as_quotes: bool,
        is_stream_mode: bool,
    ) -> anyhow::Result<()> {
        let sender = self.data_sender.clone();
        let cancel = self.cancellation_token.clone();
        let stream_active = self.stream_active.clone();

        let future = async move {
            let mut reconnect_delay = Duration::from_secs(WS_INITIAL_RECONNECT_DELAY_SECS);
            let instrument_map = instrument_map;

            // Process the initial (already-connected) stream
            let should_reconnect = Self::run_ws_session(
                ws_stream,
                &cancel,
                &sender,
                &instrument_map,
                &book_snapshot_output,
                extract_bbo_as_quotes,
            )
            .await;

            if !should_reconnect || !is_stream_mode || cancel.is_cancelled() {
                stream_active.store(false, Ordering::Release);
                return;
            }

            // Mark disconnected while reconnecting so health checks see the outage
            stream_active.store(false, Ordering::Release);

            // Reconnection loop (stream mode only)
            loop {
                log::warn!(
                    "Stream disconnected, reconnecting in {}s",
                    reconnect_delay.as_secs()
                );

                tokio::select! {
                    () = tokio::time::sleep(reconnect_delay) => {}
                    () = cancel.cancelled() => break,
                }

                reconnect_delay = std::cmp::min(
                    reconnect_delay * 2,
                    Duration::from_secs(WS_MAX_RECONNECT_DELAY_SECS),
                );

                // Reconnect WS first (critical path), then refresh instruments
                let ws_request = match build_ws_request(&url) {
                    Ok(request) => request,
                    Err(_) => {
                        log::error!(
                            "Failed to build Tardis Machine request: {}",
                            url_origin(&url)
                        );
                        break;
                    }
                };

                let ws_result = tokio::select! {
                    result = connect_async(ws_request) => Some(result),
                    () = cancel.cancelled() => None,
                };

                let Some(ws_result) = ws_result else {
                    break;
                };

                match ws_result {
                    Ok((ws_stream, _)) => {
                        log::info!("Reconnected to Tardis Machine");
                        stream_active.store(true, Ordering::Release);
                        reconnect_delay = Duration::from_secs(WS_INITIAL_RECONNECT_DELAY_SECS);

                        let should_reconnect = Self::run_ws_session(
                            ws_stream,
                            &cancel,
                            &sender,
                            &instrument_map,
                            &book_snapshot_output,
                            extract_bbo_as_quotes,
                        )
                        .await;

                        if !should_reconnect || cancel.is_cancelled() {
                            break;
                        }

                        stream_active.store(false, Ordering::Release);
                    }
                    Err(_) => {
                        if cancel.is_cancelled() {
                            break;
                        }

                        log::warn!(
                            "Failed to reconnect to Tardis Machine: {}, retrying in {}s",
                            url_origin(&url),
                            reconnect_delay.as_secs()
                        );
                    }
                }
            }

            stream_active.store(false, Ordering::Release);
        };

        self.tasks
            .spawn(future)
            .map_err(|e| anyhow::anyhow!("failed to register Tardis stream task: {e}"))?;
        Ok(())
    }

    /// Runs a single WebSocket session: starts heartbeat, processes messages,
    /// and returns whether the caller should attempt reconnection.
    async fn run_ws_session(
        ws_stream: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        cancel: &CancellationToken,
        sender: &EventSender<DataEvent>,
        instrument_map: &AHashMap<TardisInstrumentKey, Arc<TardisInstrumentMiniInfo>>,
        book_snapshot_output: &BookSnapshotOutput,
        extract_bbo_as_quotes: bool,
    ) -> bool {
        let (mut writer, mut reader) = ws_stream.split();

        let heartbeat_token = cancel.child_token();
        let heartbeat_signal = heartbeat_token.clone();

        let heartbeat = async move {
            let mut interval =
                tokio::time::interval(Duration::from_secs(WS_HEARTBEAT_INTERVAL_SECS));

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        log::trace!("Sending PING");

                        if writer.send(tungstenite::Message::Ping(vec![].into())).await.is_err() {
                            log::debug!("Heartbeat send failed");
                            break;
                        }
                    }
                    () = heartbeat_signal.cancelled() => break,
                }
            }
        };

        let message_loop = async {
            let should_reconnect = Self::run_ws_loop(
                &mut reader,
                cancel,
                sender,
                instrument_map,
                book_snapshot_output,
                extract_bbo_as_quotes,
            )
            .await;
            heartbeat_token.cancel();
            should_reconnect
        };
        let (should_reconnect, ()) = tokio::join!(message_loop, heartbeat);
        should_reconnect
    }

    /// Extracts and sends all data events from a `DerivativeTicker` message:
    /// funding rate, mark price, and index price. Only emits events when values
    /// change from the previous update. Returns `false` if the channel is broken
    /// and the caller should exit the loop.
    fn send_derivative_ticker_events(
        ws_msg: &WsMessage,
        info: &Arc<TardisInstrumentMiniInfo>,
        sender: &EventSender<DataEvent>,
        cache: &mut DerivativeTickerCache,
    ) -> bool {
        if let Some(funding) = parse_tardis_ws_message_funding_rate(ws_msg.clone(), info)
            && cache.should_emit_funding_rate(&funding)
            && sender
                .send(DataEvent::Data(Data::FundingRate(funding)))
                .is_err()
        {
            return false;
        }

        if let WsMessage::DerivativeTicker(msg) = ws_msg {
            if let Ok(Some(mark_price)) =
                parse_derivative_ticker_mark_price(msg, info.instrument_id, info.price_precision)
                && cache.should_emit_mark_price(&mark_price)
                && sender
                    .send(DataEvent::Data(Data::MarkPrice(mark_price)))
                    .is_err()
            {
                return false;
            }

            if let Ok(Some(index_price)) =
                parse_derivative_ticker_index_price(msg, info.instrument_id, info.price_precision)
                && cache.should_emit_index_price(&index_price)
                && sender
                    .send(DataEvent::Data(Data::IndexPrice(index_price)))
                    .is_err()
            {
                return false;
            }
        }

        true
    }

    /// Processes WebSocket messages until the stream ends, an error occurs, or
    /// the cancellation token fires. Returns `true` if the caller should attempt
    /// reconnection (stream mode only).
    async fn run_ws_loop(
        reader: &mut futures_util::stream::SplitStream<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
        >,
        cancel: &CancellationToken,
        sender: &EventSender<DataEvent>,
        instrument_map: &AHashMap<TardisInstrumentKey, Arc<TardisInstrumentMiniInfo>>,
        book_snapshot_output: &BookSnapshotOutput,
        extract_bbo_as_quotes: bool,
    ) -> bool {
        let mut ticker_cache = DerivativeTickerCache::default();

        loop {
            let msg = tokio::select! {
                msg = reader.next() => msg,
                () = cancel.cancelled() => {
                    log::debug!("Stream task cancelled");
                    return false;
                }
            };

            match msg {
                Some(Ok(tungstenite::Message::Text(text))) => match decode_ws_message(&text) {
                    Ok(ws_msg) => {
                        if matches!(ws_msg, WsMessage::Disconnect(_)) {
                            log::debug!("Received disconnect message");
                            continue;
                        }

                        let info = determine_instrument_info(&ws_msg, instrument_map);

                        if let Some(info) = info {
                            if matches!(ws_msg, WsMessage::DerivativeTicker(_)) {
                                if !Self::send_derivative_ticker_events(
                                    &ws_msg,
                                    &info,
                                    sender,
                                    &mut ticker_cache,
                                ) {
                                    return false;
                                }
                            } else {
                                let data = parse_tardis_ws_message_data(
                                    ws_msg,
                                    &info,
                                    book_snapshot_output,
                                    extract_bbo_as_quotes,
                                );

                                for data in data {
                                    if let Err(e) = sender.send(DataEvent::Data(data)) {
                                        log::error!("Failed to send data event: {e}");
                                        return false;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        log::error!(
                            "Failed to deserialize message at line {}, column {}",
                            e.line(),
                            e.column()
                        );
                    }
                },
                Some(Ok(tungstenite::Message::Close(Some(frame))))
                    if is_unsupported_streaming_error(&frame.reason) =>
                {
                    log::error!("Tardis Machine rejected streaming");
                    return false;
                }
                Some(Ok(tungstenite::Message::Close(frame))) => {
                    if let Some(frame) = frame {
                        log::debug!("WebSocket closed: {}", frame.code);
                    } else {
                        log::debug!("WebSocket closed");
                    }
                    return true;
                }
                Some(Ok(_)) => {}
                Some(Err(_)) => {
                    log::warn!("WebSocket error");
                    return true;
                }
                None => {
                    log::debug!("Stream ended");
                    return true;
                }
            }
        }
    }
}

#[async_trait::async_trait(?Send)]
impl DataClient for TardisDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        None // Tardis is multi-venue
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::info!("Starting {}", self.client_id);
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::info!("Stopping {}", self.client_id);
        self.tasks.begin_shutdown();
        self.stream_active.store(false, Ordering::Release);
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.tasks.begin_shutdown();
        self.stream_active.store(false, Ordering::Release);
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        self.stop()
    }

    fn is_connected(&self) -> bool {
        self.stream_active.load(Ordering::Acquire)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    fn subscribe_mark_prices(&mut self, _cmd: SubscribeMarkPrices) -> anyhow::Result<()> {
        Ok(())
    }

    fn subscribe_index_prices(&mut self, _cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        Ok(())
    }

    fn subscribe_funding_rates(&mut self, _cmd: SubscribeFundingRates) -> anyhow::Result<()> {
        Ok(())
    }

    fn unsubscribe_mark_prices(&mut self, _cmd: &UnsubscribeMarkPrices) -> anyhow::Result<()> {
        Ok(())
    }

    fn unsubscribe_index_prices(&mut self, _cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        Ok(())
    }

    fn unsubscribe_funding_rates(&mut self, _cmd: &UnsubscribeFundingRates) -> anyhow::Result<()> {
        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.is_connected() && self.tasks.is_open() {
            return Ok(());
        }

        match (
            self.config.options.as_slice(),
            self.config.stream_options.as_slice(),
        ) {
            ([], []) => {
                anyhow::bail!("Either replay `options` or `stream_options` must be provided")
            }
            ([], stream_options) => validate_stream_options(stream_options)?,
            _ => {}
        }

        if !self.tasks.is_open() {
            self.tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
                .await
                .map_err(|e| anyhow::anyhow!("Failed to terminate Tardis tasks: {e}"))?;
            self.tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start Tardis task generation: {e}"))?;
            self.cancellation_token = self.tasks.cancellation_token();
        }

        let is_stream_mode = self.is_stream_mode();
        let book_snapshot_output = self.config.book_snapshot_output.clone();
        let extract_bbo_as_quotes = self.config.extract_bbo_as_quotes;

        let http_client = TardisHttpClient::new(
            self.config
                .api_key
                .as_ref()
                .map(|value| value.expose_secret()),
            self.config
                .tardis_http_url
                .as_ref()
                .map(|value| value.expose_secret()),
            None,
            self.config.normalize_symbols,
            self.config
                .proxy_url
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
        )?;

        let exchanges: AHashSet<_> = if is_stream_mode {
            self.config
                .stream_options
                .iter()
                .map(|opt| opt.exchange)
                .collect()
        } else {
            self.config.options.iter().map(|opt| opt.exchange).collect()
        };

        let base_url = resolve_ws_base_url(
            self.config
                .tardis_ws_url
                .as_ref()
                .map(|value| value.expose_secret()),
        )?;
        let (instrument_map, instruments) = http_client
            .bootstrap_instruments(&exchanges)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to bootstrap instruments: {e}"))?;

        for instrument in instruments {
            if let Err(e) = self.data_sender.send(DataEvent::Data(instrument.into())) {
                log::error!("Failed to send instrument event: {e}");
            }
        }

        let url = self.build_ws_url(&base_url)?;

        let mode_label = if is_stream_mode { "stream" } else { "replay" };
        log::info!("Connecting to Tardis Machine {mode_label}");
        log::debug!("URL: {}", url_origin(&url));

        let (ws_stream, _) = connect_async(build_ws_request(&url)?)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to connect to Tardis Machine: {e}"))?;

        log::info!("Connected to Tardis Machine");

        self.stream_active.store(true, Ordering::Release);

        if let Err(e) = self.spawn_ws_task(
            ws_stream,
            url,
            instrument_map,
            book_snapshot_output,
            extract_bbo_as_quotes,
            is_stream_mode,
        ) {
            self.stream_active.store(false, Ordering::Release);
            self.tasks.begin_shutdown();

            if let Err(teardown_error) = self
                .tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
                .await
            {
                return Err(e.context(format!("Tardis startup teardown failed: {teardown_error}")));
            }
            return Err(e);
        }

        log::info!("Connected: {}", self.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.tasks.begin_shutdown();
        let had_tasks = !self.tasks.is_empty();
        let tasks_result = self
            .tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate Tardis tasks: {e}"));

        if had_tasks {
            log::info!("Disconnected: {}", self.client_id);
        }

        self.stream_active.store(false, Ordering::Release);

        tasks_result
    }
}

/// Builds a Tardis Machine WebSocket handshake request carrying the Nautilus
/// user agent.
fn build_ws_request(url: &str) -> anyhow::Result<tungstenite::http::Request<()>> {
    let mut request = url
        .into_client_request()
        .map_err(|e| anyhow::anyhow!("Failed to build Tardis Machine WebSocket request: {e}"))?;
    request
        .headers_mut()
        .insert(USER_AGENT, HeaderValue::from_static(NAUTILUS_USER_AGENT));
    Ok(request)
}

#[cfg(test)]
mod tests {
    use jiff::civil::Date;
    use nautilus_common::live::runner::set_data_event_sender;
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::identifiers::InstrumentId;
    use rstest::rstest;

    use super::*;
    use crate::{
        common::{consts::TARDIS_CLIENT_ID, enums::TardisExchange},
        config::TardisDataClientConfig,
        machine::types::{ReplayNormalizedRequestOptions, StreamNormalizedRequestOptions},
    };

    #[rstest]
    #[case("mark")]
    #[case("index")]
    #[case("funding")]
    fn test_reference_price_list_hooks_remain_noops(#[case] family: &str) {
        setup_test_env();
        let mut client =
            TardisDataClient::new(*TARDIS_CLIENT_ID, TardisDataClientConfig::default()).unwrap();
        let ids = [
            InstrumentId::from("BTCUSDT.BINANCE"),
            InstrumentId::from("ETHUSDT.BINANCE"),
        ];
        let command_id = UUID4::new();
        let ts_init = UnixNanos::from(17);

        let subscribe = match family {
            "mark" => client.subscribe_mark_prices(SubscribeMarkPrices::new(
                ids,
                Some(*TARDIS_CLIENT_ID),
                None,
                command_id,
                ts_init,
                None,
                None,
            )),
            "index" => client.subscribe_index_prices(SubscribeIndexPrices::new(
                ids,
                Some(*TARDIS_CLIENT_ID),
                None,
                command_id,
                ts_init,
                None,
                None,
            )),
            "funding" => client.subscribe_funding_rates(SubscribeFundingRates::new(
                ids,
                Some(*TARDIS_CLIENT_ID),
                None,
                command_id,
                ts_init,
                None,
                None,
            )),
            _ => unreachable!(),
        };

        let unsubscribe = match family {
            "mark" => client.unsubscribe_mark_prices(&UnsubscribeMarkPrices::new(
                ids,
                Some(*TARDIS_CLIENT_ID),
                None,
                command_id,
                ts_init,
                None,
                None,
            )),
            "index" => client.unsubscribe_index_prices(&UnsubscribeIndexPrices::new(
                ids,
                Some(*TARDIS_CLIENT_ID),
                None,
                command_id,
                ts_init,
                None,
                None,
            )),
            "funding" => client.unsubscribe_funding_rates(&UnsubscribeFundingRates::new(
                ids,
                Some(*TARDIS_CLIENT_ID),
                None,
                command_id,
                ts_init,
                None,
                None,
            )),
            _ => unreachable!(),
        };

        assert!(subscribe.is_ok());
        assert!(unsubscribe.is_ok());
        assert!(!client.is_connected());
    }

    #[rstest]
    #[case(vec![], "Either replay `options` or `stream_options` must be provided")]
    #[case(
        vec![TardisExchange::Bitmex],
        "Unsupported Tardis streaming exchange: bitmex (historical-only; use replay options)"
    )]
    #[case(
        vec![TardisExchange::Deribit, TardisExchange::Bitmex],
        "Unsupported Tardis streaming exchange: bitmex (historical-only; use replay options)"
    )]
    #[tokio::test]
    async fn test_connect_rejects_invalid_stream_options_before_network_access(
        #[case] exchanges: Vec<TardisExchange>,
        #[case] expected_error: &str,
    ) {
        setup_test_env();

        let config = TardisDataClientConfig {
            api_key: Some("test-key".into()),
            tardis_http_url: Some("http://127.0.0.1:0".into()),
            tardis_ws_url: Some("ws://127.0.0.1:0".into()),
            stream_options: exchanges
                .into_iter()
                .map(|exchange| StreamNormalizedRequestOptions {
                    exchange,
                    symbols: None,
                    data_types: vec!["trade".to_string()],
                    with_disconnect_messages: None,
                    timeout_interval_ms: None,
                })
                .collect(),
            ..Default::default()
        };

        let mut client = TardisDataClient::new(*TARDIS_CLIENT_ID, config).unwrap();

        let error = client.connect().await.unwrap_err();

        assert_eq!(error.to_string(), expected_error);
        assert!(client.is_disconnected());
    }

    #[rstest]
    #[case(
        "Error: Real-time streaming is not supported for exchange bitmex",
        false
    )]
    #[case(
        "Error: Real-time streaming is not supported for exchange coinflex",
        false
    )]
    #[case("Too many subsequent errors when connecting to deribit WS API", true)]
    #[tokio::test]
    async fn test_ws_session_close_reconnect_policy(
        #[case] reason: &'static str,
        #[case] expected_reconnect: bool,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
            websocket
                .close(Some(tungstenite::protocol::CloseFrame {
                    code: tungstenite::protocol::frame::coding::CloseCode::Error,
                    reason: reason.into(),
                }))
                .await
                .unwrap();
        });

        let (websocket, _) = connect_async(format!("ws://{address}")).await.unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let reconnect = tokio::time::timeout(
            Duration::from_secs(2),
            TardisDataClient::run_ws_session(
                websocket,
                &CancellationToken::new(),
                &EventSender::from(sender),
                &AHashMap::new(),
                &BookSnapshotOutput::Deltas,
                false,
            ),
        )
        .await
        .unwrap();
        server.await.unwrap();

        assert_eq!(reconnect, expected_reconnect);
    }

    #[tokio::test]
    async fn test_unsupported_exchange_finishes_stream_task_without_reconnecting() {
        setup_test_env();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
            websocket
                .close(Some(tungstenite::protocol::CloseFrame {
                    code: tungstenite::protocol::frame::coding::CloseCode::Error,
                    reason: "Error: Real-time streaming is not supported for exchange bitmex"
                        .into(),
                }))
                .await
                .unwrap();

            listener
        });

        let (websocket, _) = connect_async(&url).await.unwrap();
        let client =
            TardisDataClient::new(*TARDIS_CLIENT_ID, TardisDataClientConfig::default()).unwrap();
        client.stream_active.store(true, Ordering::Release);
        client
            .spawn_ws_task(
                websocket,
                url,
                AHashMap::new(),
                BookSnapshotOutput::Deltas,
                false,
                true,
            )
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while !client.tasks.all_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Unsupported exchange must finish the task without reconnecting");

        let listener = server.await.unwrap();

        assert!(client.is_disconnected());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }

    #[rstest]
    fn test_build_ws_request_rejects_invalid_url() {
        assert!(build_ws_request("not a url").is_err());
    }

    fn setup_test_env() {
        use std::cell::OnceCell;

        thread_local! {
            static INIT: OnceCell<()> = const { OnceCell::new() };
        }

        INIT.with(|cell| {
            cell.get_or_init(|| {
                let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
                set_data_event_sender(sender);
            });
        });
    }

    #[rstest]
    fn test_build_ws_url_injects_derivative_ticker() {
        setup_test_env();

        let config = TardisDataClientConfig {
            options: vec![ReplayNormalizedRequestOptions {
                exchange: TardisExchange::BinanceFutures,
                symbols: Some(vec!["BTCUSDT".to_string()]),
                from: Date::new(2024, 1, 1).unwrap(),
                to: Date::new(2024, 1, 2).unwrap(),
                data_types: vec!["trade".to_string()],
                with_disconnect_messages: Some(false),
            }],
            ..Default::default()
        };

        let client = TardisDataClient::new(*TARDIS_CLIENT_ID, config).unwrap();
        let url = client.build_ws_url("ws://localhost:8001").unwrap();

        assert!(
            url.contains("derivative_ticker"),
            "URL should contain derivative_ticker but was: {url}"
        );
        assert!(url.contains("trade"), "URL should still contain trade");
    }

    #[rstest]
    fn test_build_ws_url_does_not_duplicate_derivative_ticker() {
        setup_test_env();

        let config = TardisDataClientConfig {
            options: vec![ReplayNormalizedRequestOptions {
                exchange: TardisExchange::BinanceFutures,
                symbols: Some(vec!["BTCUSDT".to_string()]),
                from: Date::new(2024, 1, 1).unwrap(),
                to: Date::new(2024, 1, 2).unwrap(),
                data_types: vec!["trade".to_string(), "derivative_ticker".to_string()],
                with_disconnect_messages: Some(false),
            }],
            ..Default::default()
        };

        let client = TardisDataClient::new(*TARDIS_CLIENT_ID, config).unwrap();
        let ws_url = client.build_ws_url("ws://localhost:8001").unwrap();

        let decoded = urlencoding::decode(ws_url.split("options=").nth(1).unwrap()).unwrap();
        let count = decoded.matches("derivative_ticker").count();
        assert_eq!(count, 1, "derivative_ticker should appear exactly once");
    }

    #[rstest]
    fn test_stop_marks_client_disconnected_synchronously() {
        setup_test_env();

        let mut client =
            TardisDataClient::new(*TARDIS_CLIENT_ID, TardisDataClientConfig::default()).unwrap();
        client.stream_active.store(true, Ordering::Release);

        client.stop().unwrap();

        assert!(client.is_disconnected());
    }

    #[rstest]
    fn test_reset_marks_client_disconnected_synchronously() {
        setup_test_env();

        let mut client =
            TardisDataClient::new(*TARDIS_CLIENT_ID, TardisDataClientConfig::default()).unwrap();
        client.stream_active.store(true, Ordering::Release);

        client.reset().unwrap();

        assert!(client.is_disconnected());
    }
}
