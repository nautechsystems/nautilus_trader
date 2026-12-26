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

//! Aperiodic data client for native instrument definitions plus historical and live custom data.
//!
//! Route both data operations by client ID using [`AperiodicDataset::data_type`]. The first
//! subscription opens the WebSocket. Set `snapshot` and `since` in subscription parameters for
//! best-effort snapshots and retained replay. The session restores active subscriptions with
//! replay and bounded Parquet recovery after reconnect.

use std::{fmt::Debug, future::Future, sync::Arc, time::Duration};

use async_trait::async_trait;
use nautilus_common::{
    clients::DataClient,
    live::sender::EventSender,
    messages::{
        DataEvent,
        data::{
            CustomDataResponse, DataRequestFailed, DataResponse, InstrumentResponse,
            InstrumentsResponse, RequestCustomData, RequestInstrument, RequestInstruments,
            SubscribeCustomData, UnsubscribeCustomData,
        },
    },
};
use nautilus_core::{
    Params, UUID4, UnixNanos, datetime::try_datetime_to_unix_nanos, time::get_atomic_clock_realtime,
};
use nautilus_live::task::TaskGroup;
use nautilus_model::{
    data::{CustomDataTrait, DataType},
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
};
use parking_lot::Mutex;

use crate::{
    common::{
        data_types::{AperiodicAggregate, AperiodicDataset, AperiodicFlow, AperiodicOhlcv},
        series::{AperiodicChannel, AperiodicClock, AperiodicInterval, AperiodicSeries},
        symbol::AperiodicInstrument,
    },
    config::{AperiodicDataClientConfig, resolve_api_key},
    http::{client::BinanceMetadataClient, parse::parse_definition},
    loaders::{AperiodicDataLoader, HistoryRange, REQUEST_TIMEOUT},
    websocket::{StreamOptions, StreamSession},
};

const TASK_GRACE: Duration = Duration::from_secs(1);

/// Data client for Aperiodic aggregate history and live subscriptions.
pub struct AperiodicDataClient {
    client_id: ClientId,
    config: AperiodicDataClientConfig,
    binance: Option<Arc<BinanceMetadataClient>>,
    history: Arc<AperiodicDataLoader>,
    sender: EventSender<DataEvent>,
    requests: TaskGroup,
    stream: StreamSession,
    request_state: Arc<Mutex<RequestState>>,
    session_established: bool,
}

impl AperiodicDataClient {
    /// Creates a client and resolves its API key without making a network request.
    ///
    /// # Errors
    ///
    /// Returns an error if the API key or REST URL is invalid or if an HTTP client cannot be created.
    pub fn new(
        client_id: ClientId,
        config: AperiodicDataClientConfig,
        sender: EventSender<DataEvent>,
    ) -> anyhow::Result<Self> {
        let api_key = resolve_api_key(config.api_key.clone())?;
        let history = Arc::new(AperiodicDataLoader::with_api_key(&config, &api_key)?);
        let stream = StreamSession::new(config.base_url_ws.clone(), api_key, Arc::clone(&history));
        let binance = config
            .publish_instrument
            .then(|| BinanceMetadataClient::new(config.base_url_http_binance.as_deref()))
            .transpose()?
            .map(Arc::new);

        Ok(Self {
            client_id,
            config,
            binance,
            history,
            sender,
            requests: TaskGroup::new(),
            stream,
            request_state: Arc::default(),
            session_established: false,
        })
    }
}

#[async_trait(?Send)]
impl DataClient for AperiodicDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        None
    }

    fn allows_implicit_default_routing(&self) -> bool {
        false
    }

    fn start(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.session_established = false;
        self.stream.stop();
        let mut state = self.request_state.lock();
        self.requests.abort();
        state.published = None;
        for request_id in state.pending.drain(..) {
            send_request_result(
                &self.sender,
                request_failed(request_id, "Aperiodic client disconnected".into()),
            );
        }

        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.stop()?;
        self.stream.clear();
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        self.reset()
    }

    fn is_connected(&self) -> bool {
        self.session_established
    }

    fn is_disconnected(&self) -> bool {
        !self.session_established
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.session_established {
            return Ok(());
        }

        if !self.requests.is_open() {
            self.requests
                .finish_shutdown(Duration::ZERO, TASK_GRACE)
                .await?;
            self.requests.start_generation()?;
        }

        if let Some(binance) = &self.binance {
            let instrument = fetch_definition(binance).await?;
            publish_definition(
                &mut self.request_state.lock().published,
                &self.sender,
                instrument,
            )?;
        }

        self.stream.start(self.sender.clone()).await?;
        self.session_established = true;
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.stop()?;
        let (requests, stream) = tokio::join!(
            self.requests.finish_shutdown(Duration::ZERO, TASK_GRACE),
            self.stream.finish_shutdown(),
        );
        requests?;
        stream
    }

    fn subscribe(&mut self, cmd: SubscribeCustomData) -> anyhow::Result<()> {
        if cmd.data_type.type_name() == AperiodicChannel::TYPE_NAME {
            let channel = self.subscription_channel(cmd.client_id, cmd.venue, &cmd.data_type)?;
            let options = stream_options(cmd.params.as_ref(), channel.interval)?;
            return self.stream.set_channel_demand(channel, Some(options));
        }

        let series = self.subscription_series(cmd.client_id, cmd.venue, &cmd.data_type)?;
        let options = stream_options(cmd.params.as_ref(), series.interval)?;
        self.stream.set_demand(series, Some(options))
    }

    fn unsubscribe(&mut self, cmd: &UnsubscribeCustomData) -> anyhow::Result<()> {
        if cmd.data_type.type_name() == AperiodicChannel::TYPE_NAME {
            let channel = self.subscription_channel(cmd.client_id, cmd.venue, &cmd.data_type)?;
            return self.stream.set_channel_demand(channel, None);
        }

        let series = self.subscription_series(cmd.client_id, cmd.venue, &cmd.data_type)?;
        self.stream.set_demand(series, None)
    }

    fn request_data(&self, request: RequestCustomData) -> anyhow::Result<()> {
        anyhow::ensure!(
            request.client_id == self.client_id,
            "Invalid Aperiodic request client ID"
        );
        anyhow::ensure!(
            request.data_type.type_name() != AperiodicChannel::TYPE_NAME,
            "Aperiodic channels are live only"
        );
        let series = series_identity(&request.data_type, "history")?;
        let range = history_range(&request)?;
        let venue = series.instrument_id().map(|id| id.venue);
        let loader = Arc::clone(&self.history);
        self.spawn_request(
            request.request_id,
            async move {
                loader
                    .request_series_range(&series, range, request.limit, REQUEST_TIMEOUT)
                    .await
            },
            move |rows, _, _| {
                Ok(DataResponse::Data(CustomDataResponse::new(
                    request.request_id,
                    request.client_id,
                    venue,
                    request.data_type,
                    rows,
                    Some(range.start),
                    Some(range.end),
                    get_atomic_clock_realtime().get_time_ns(),
                    request.params,
                )))
            },
        )
    }

    fn request_instrument(&self, request: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;
        anyhow::ensure!(
            AperiodicInstrument::from_instrument_id(instrument_id)?
                == AperiodicInstrument::BinanceBtcUsdt,
            "Aperiodic instrument definition is provided by the native venue client",
        );
        let client_id = self.client_id;
        let start = request.start.map(try_datetime_to_unix_nanos).transpose()?;
        let end = request.end.map(try_datetime_to_unix_nanos).transpose()?;
        self.request_definition(request.request_id, start, end, move |data, ts_init| {
            DataResponse::Instrument(Box::new(InstrumentResponse::new(
                request.request_id,
                client_id,
                instrument_id,
                data,
                start,
                end,
                ts_init,
                request.params,
            )))
        })
    }

    fn request_instruments(&self, request: RequestInstruments) -> anyhow::Result<()> {
        let native_venue = AperiodicInstrument::BinanceBtcUsdt.instrument_id().venue;

        if let Some(venue) = request.venue {
            anyhow::ensure!(
                venue == native_venue,
                "Unsupported Aperiodic venue: {venue}"
            );
        }

        let client_id = self.client_id;
        let start = request.start.map(try_datetime_to_unix_nanos).transpose()?;
        let end = request.end.map(try_datetime_to_unix_nanos).transpose()?;
        self.request_definition(request.request_id, start, end, move |data, ts_init| {
            DataResponse::Instruments(InstrumentsResponse::new(
                request.request_id,
                client_id,
                native_venue,
                vec![data],
                start,
                end,
                ts_init,
                request.params,
            ))
        })
    }
}

impl Debug for AperiodicDataClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(AperiodicDataClient))
            .field("client_id", &self.client_id)
            .field("config", &self.config)
            .field("session_established", &self.session_established)
            .finish_non_exhaustive()
    }
}

impl Drop for AperiodicDataClient {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl AperiodicDataClient {
    fn subscription_channel(
        &self,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        data_type: &DataType,
    ) -> anyhow::Result<AperiodicChannel> {
        anyhow::ensure!(
            client_id.is_none_or(|id| id == self.client_id) && venue.is_none(),
            "Invalid Aperiodic channel subscription route"
        );

        let value = |name| {
            data_type
                .metadata()
                .and_then(|metadata| metadata.get_str(name))
                .ok_or_else(|| anyhow::anyhow!("Aperiodic channel requires {name} metadata"))
        };

        let channel = AperiodicChannel::new(
            value("dataset")?.parse()?,
            value("exchange")?,
            value("interval")?.parse()?,
        )?;

        let expected = channel.data_type();
        anyhow::ensure!(
            data_type.metadata() == expected.metadata()
                && data_type.identifier().is_none()
                && data_type.topic() == expected.topic(),
            "Invalid Aperiodic channel data type"
        );
        Ok(channel)
    }

    fn subscription_series(
        &self,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        data_type: &DataType,
    ) -> anyhow::Result<AperiodicSeries> {
        anyhow::ensure!(
            client_id.is_none_or(|id| id == self.client_id),
            "Invalid Aperiodic subscription client ID",
        );
        let series = series_identity(data_type, "subscription")?;
        anyhow::ensure!(
            series.clock == AperiodicClock::Arrival,
            "Aperiodic WebSocket subscriptions require the arrival clock",
        );
        anyhow::ensure!(
            venue.is_none_or(|venue| Some(venue) == series.instrument_id().map(|id| id.venue)),
            "Invalid Aperiodic subscription venue",
        );
        Ok(series)
    }

    fn request_definition(
        &self,
        request_id: UUID4,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        response: impl FnOnce(InstrumentAny, UnixNanos) -> DataResponse + Send + 'static,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.config.publish_instrument,
            "Aperiodic instrument publication is disabled; request the instrument from Binance",
        );
        let binance = self
            .binance
            .clone()
            .expect("instrument publisher has a Binance HTTP client");

        self.spawn_request(
            request_id,
            async move { fetch_definition(&binance).await },
            move |data, state, sender| {
                let data = if start.is_none() && end.is_none() {
                    publish_definition(&mut state.published, sender, data)?
                } else {
                    let observed = data.ts_init();
                    anyhow::ensure!(
                        start.is_none_or(|bound| observed >= bound)
                            && end.is_none_or(|bound| observed <= bound),
                        "Current Binance definition is outside the requested time range",
                    );
                    data
                };

                Ok(response(data, get_atomic_clock_realtime().get_time_ns()))
            },
        )
    }

    fn spawn_request<T: Send + 'static>(
        &self,
        request_id: UUID4,
        fetch: impl Future<Output = anyhow::Result<T>> + Send + 'static,
        respond: impl FnOnce(
            T,
            &mut RequestState,
            &EventSender<DataEvent>,
        ) -> anyhow::Result<DataResponse>
        + Send
        + 'static,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(self.session_established, "Aperiodic client is disconnected");

        let sender = self.sender.clone();
        let cancel = self.requests.cancellation_token();
        let request_state = Arc::clone(&self.request_state);
        let mut state = self.request_state.lock();
        anyhow::ensure!(
            !state.pending.contains(&request_id),
            "Duplicate Aperiodic request ID: {request_id}",
        );

        // Keep the nested HTTP retry futures off the task admission stack
        let fetch = Box::pin(fetch);
        self.requests.spawn(async move {
            let Some(result) = cancel.run_until_cancelled(fetch).await else {
                return;
            };

            let mut state = request_state.lock();

            if cancel.is_cancelled() {
                return;
            }

            let Some(index) = state.pending.iter().position(|id| *id == request_id) else {
                return;
            };

            state.pending.remove(index);

            let event = match result.and_then(|data| respond(data, &mut state, &sender)) {
                Ok(response) => DataEvent::Response(response),
                Err(e) => request_failed(request_id, format!("{e:#}")),
            };

            send_request_result(&sender, event);
        })?;

        state.pending.push(request_id);

        Ok(())
    }
}

#[derive(Default)]
struct RequestState {
    published: Option<InstrumentAny>,
    pending: Vec<UUID4>,
}

fn stream_options(
    params: Option<&Params>,
    interval: AperiodicInterval,
) -> anyhow::Result<StreamOptions> {
    let mut options = StreamOptions::default();

    let Some(params) = params else {
        return Ok(options);
    };

    if let Some(since) = params.get("since") {
        let since_ms = since.as_i64().ok_or_else(|| {
            anyhow::anyhow!("Aperiodic since must be an epoch millisecond integer")
        })?;

        let open = UnixNanos::from_millis_checked(since_ms)
            .ok_or_else(|| anyhow::anyhow!("Aperiodic since is out of range"))?;
        anyhow::ensure!(
            interval.seconds() >= 60,
            "Aperiodic since requires an interval of 1 minute or longer"
        );
        anyhow::ensure!(
            open.as_u64().is_multiple_of(interval.nanoseconds()),
            "Aperiodic since must align to the interval open"
        );
        options.since = Some(open);
    }

    if let Some(snapshot) = params.get("snapshot") {
        options.snapshot = snapshot
            .as_bool()
            .ok_or_else(|| anyhow::anyhow!("Aperiodic snapshot must be a boolean"))?;
    }

    Ok(options)
}

fn series_identity(data_type: &DataType, operation: &str) -> anyhow::Result<AperiodicSeries> {
    if data_type.type_name() == AperiodicAggregate::type_name_static() {
        return provider_identity(data_type, operation);
    }

    let dataset = match data_type.type_name() {
        name if name == AperiodicOhlcv::type_name_static() => AperiodicDataset::Ohlcv,
        name if name == AperiodicFlow::type_name_static() => AperiodicDataset::Flow,
        name => anyhow::bail!("Unsupported Aperiodic dataset: {name}"),
    };

    let instrument_id: InstrumentId = data_type
        .identifier()
        .ok_or_else(|| anyhow::anyhow!("Aperiodic {operation} requires an instrument ID"))?
        .parse()?;
    let instrument = AperiodicInstrument::from_instrument_id(instrument_id)?;
    anyhow::ensure!(
        instrument == AperiodicInstrument::BinanceBtcUsdt,
        "Invalid Aperiodic {operation} instrument ID",
    );
    let expected_type = dataset.data_type(instrument);
    anyhow::ensure!(
        data_type.metadata() == expected_type.metadata(),
        "Aperiodic {operation} requires interval=1m and timestamp_type=true metadata",
    );
    anyhow::ensure!(
        data_type.topic() == expected_type.topic(),
        "Invalid Aperiodic {operation} data topic",
    );
    Ok(AperiodicSeries::from_instrument(dataset, instrument))
}

fn provider_identity(data_type: &DataType, operation: &str) -> anyhow::Result<AperiodicSeries> {
    let value = |name| {
        data_type
            .metadata()
            .and_then(|metadata| metadata.get(name))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("Aperiodic {operation} requires {name} metadata"))
    };

    let series = AperiodicSeries::new(
        value("dataset")?.parse()?,
        value("exchange")?,
        value("symbol")?,
        value("interval")?.parse()?,
        value("timestamp_type")?.parse()?,
    )?;

    let expected = series.data_type();
    anyhow::ensure!(
        data_type.type_name() == expected.type_name()
            && data_type.metadata() == expected.metadata()
            && data_type.topic() == expected.topic(),
        "Invalid Aperiodic {operation} data type",
    );
    Ok(series)
}

fn history_range(request: &RequestCustomData) -> anyhow::Result<HistoryRange> {
    let (Some(start), Some(end)) = (request.start, request.end) else {
        anyhow::bail!("Aperiodic history requires start and end bounds");
    };

    HistoryRange::new(
        try_datetime_to_unix_nanos(start)?,
        try_datetime_to_unix_nanos(end)?,
    )
}

fn request_failed(request_id: UUID4, reason: String) -> DataEvent {
    DataEvent::RequestFailed(DataRequestFailed {
        request_id,
        reason,
        response: None,
    })
}

fn send_request_result(sender: &EventSender<DataEvent>, event: DataEvent) {
    if let Err(e) = sender.send(event) {
        log::error!("Failed to send Aperiodic request result: {e}");
    }
}

async fn fetch_definition(binance: &BinanceMetadataClient) -> anyhow::Result<InstrumentAny> {
    let ts_init = get_atomic_clock_realtime().get_time_ns();
    let info = binance.exchange_info().await?;
    parse_definition(&info, ts_init)
}

fn publish_definition(
    published: &mut Option<InstrumentAny>,
    sender: &EventSender<DataEvent>,
    instrument: InstrumentAny,
) -> anyhow::Result<InstrumentAny> {
    if let Some(current) = published.as_ref()
        && current.ts_init() > instrument.ts_init()
    {
        return Ok(current.clone());
    }

    let changed = published
        .as_ref()
        .is_none_or(|current| !current.same_definition(&instrument));
    if changed {
        sender.send(DataEvent::Data(instrument.clone().into()))?;
    }

    *published = Some(instrument.clone());

    Ok(instrument)
}

#[cfg(test)]
mod tests {
    use nautilus_core::string::secret::SecretString;
    use rstest::rstest;
    use serde_json::{Value, json};

    use super::*;

    const EXCHANGE_INFO: &str = include_str!("../test_data/binance_usdm_exchange_info.json");

    #[rstest]
    fn test_debug_omits_endpoint_credentials() {
        let config = AperiodicDataClientConfig::builder()
            .api_key(SecretString::from("synthetic-key"))
            .base_url_http("http://127.0.0.1/secret-path".into())
            .base_url_ws("ws://127.0.0.1/?token=secret-query".into())
            .base_url_http_binance("http://user:secret-password@127.0.0.1".into())
            .build();
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        let config_debug = format!("{config:?}");
        let loader = AperiodicDataLoader::new(&config).unwrap();
        let loader_debug = format!("{loader:?}");
        let client =
            AperiodicDataClient::new(ClientId::from("APERIODIC"), config, sender.into()).unwrap();
        let client_debug = format!("{client:?}");
        for output in [config_debug, client_debug, loader_debug] {
            for secret in [
                "synthetic-key",
                "secret-path",
                "secret-query",
                "secret-password",
            ] {
                assert!(!output.contains(secret));
            }
        }
    }

    #[rstest]
    #[case::stale("0.20", 1, 2)]
    #[case::unchanged("0.10", 3, 3)]
    fn test_publication_filters_stale_and_unchanged_definitions(
        #[case] tick: &str,
        #[case] new_ts: u64,
        #[case] expected_ts: u64,
    ) {
        let mut info: Value = serde_json::from_str(EXCHANGE_INFO).unwrap();
        let initial = parse_definition(
            &serde_json::from_value(info.clone()).unwrap(),
            UnixNanos::from(2),
        )
        .unwrap();
        info["symbols"][0]["filters"][0]["tickSize"] = json!(tick);
        let next = parse_definition(
            &serde_json::from_value(info).unwrap(),
            UnixNanos::from(new_ts),
        )
        .unwrap();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = EventSender::from(sender);
        let mut published = Some(initial.clone());

        let accepted = publish_definition(&mut published, &sender, next).unwrap();

        let latest = published.unwrap();
        assert_eq!(accepted.ts_init(), UnixNanos::from(expected_ts));
        assert!(accepted.same_definition(&initial));
        assert_eq!(latest.ts_init(), UnixNanos::from(expected_ts));
        assert!(latest.same_definition(&initial));
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[rstest]
    fn test_failed_publication_does_not_record_the_definition() {
        let info = serde_json::from_str(EXCHANGE_INFO).unwrap();
        let instrument = parse_definition(&info, UnixNanos::from(1)).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = EventSender::from(sender);
        drop(receiver);
        let mut published = None;

        let result = publish_definition(&mut published, &sender, instrument);

        assert_eq!(result.unwrap_err().to_string(), "channel closed");
        assert!(published.is_none());
    }
}
