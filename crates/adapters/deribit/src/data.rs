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

//! Live market data client implementation for the Deribit adapter.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use async_trait::async_trait;
use futures_util::StreamExt;
use indexmap::IndexMap;
use nautilus_common::{
    clients::{DataClient, execute_bar_subscriptions, execute_instrument_subscriptions},
    live::{runner::get_data_event_sender, sender::EventSender},
    log_debug, log_info,
    messages::{
        DataEvent, DataResponse,
        data::{
            BarsResponse, BookResponse, CustomDataResponse, DataRequestFailed,
            FundingRatesResponse, InstrumentResponse, InstrumentsResponse,
            OptionChainReferencePriceResponse, RequestBars, RequestBookSnapshot, RequestCustomData,
            RequestFundingRates, RequestInstrument, RequestInstruments,
            RequestOptionChainReferencePrice, RequestTrades, SubscribeBars, SubscribeBookDeltas,
            SubscribeBookDepth, SubscribeCustomData, SubscribeFundingRates, SubscribeIndexPrices,
            SubscribeInstrument, SubscribeInstrumentStatus, SubscribeInstruments,
            SubscribeMarkPrices, SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades,
            TradesResponse, UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeBookDepth,
            UnsubscribeCustomData, UnsubscribeFundingRates, UnsubscribeIndexPrices,
            UnsubscribeInstrument, UnsubscribeInstrumentStatus, UnsubscribeInstruments,
            UnsubscribeMarkPrices, UnsubscribeOptionGreeks, UnsubscribeQuotes, UnsubscribeTrades,
        },
    },
};
use nautilus_core::{
    AtomicMap, AtomicSet, Params, UUID4,
    datetime::datetime_to_unix_nanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    SocketControl,
    task::{TaskGroup, TaskGroupGuard},
};
use nautilus_model::{
    data::{CustomData, Data, DataType},
    enums::BookType,
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
    types::Price,
};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    common::{
        capabilities,
        consts::{
            DERIBIT_BOOK_DEFAULT_DEPTH, DERIBIT_BOOK_DEFAULT_GROUP, DERIBIT_BOOK_VALID_DEPTHS,
            DERIBIT_VENUE,
        },
        parse::{
            bar_spec_to_resolution, ensure_supported_bar_price_type, parse_instrument_kind_currency,
        },
    },
    config::DeribitDataClientConfig,
    data_types::{DeribitBookSummary, register_deribit_custom_data},
    http::{
        client::DeribitHttpClient,
        models::{DeribitCurrency, DeribitProductType},
    },
    websocket::{
        auth::DERIBIT_DATA_SESSION_NAME,
        client::{DeribitWebSocketClient, TRANSPORT_ACTIVE_TIMEOUT_SECS, grouped_book_channel},
        enums::{DeribitUpdateInterval, DeribitWsChannel},
        messages::NautilusWsMessage,
    },
};

/// Deribit live data client.
#[derive(Debug)]
pub struct DeribitDataClient {
    client_id: ClientId,
    config: DeribitDataClientConfig,
    http_client: DeribitHttpClient,
    ws_client: Option<DeribitWebSocketClient>,
    session_established: AtomicBool,
    cancellation_token: CancellationToken,
    session_tasks: TaskGroup,
    command_tasks: TaskGroup,
    data_sender: EventSender<DataEvent>,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    instruments_lock: Arc<Mutex<()>>,
    book_deltas_subs: Arc<Mutex<AHashMap<InstrumentId, Vec<BookDeltasSubscription>>>>,
    mark_price_subs: Arc<AtomicSet<InstrumentId>>,
    index_price_subs: Arc<AtomicSet<InstrumentId>>,
    option_greeks_subs: Arc<AtomicSet<InstrumentId>>,
    combo_leg_trade_subs: Arc<AtomicMap<InstrumentId, AHashMap<InstrumentId, usize>>>,
    clock: &'static AtomicTime,
}

impl DeribitDataClient {
    const BOOK_SUMMARY_TYPE_NAME: &'static str = "DeribitBookSummary";

    /// Creates a new [`DeribitDataClient`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if the client fails to initialize.
    pub fn new(client_id: ClientId, config: DeribitDataClientConfig) -> anyhow::Result<Self> {
        config.validate()?;

        let clock = get_atomic_clock_realtime();
        let data_sender = get_data_event_sender();
        let api_key = config
            .api_key
            .as_ref()
            .map(|value| value.expose_secret().to_owned());
        let api_secret = config
            .api_secret
            .as_ref()
            .map(|value| value.expose_secret().to_owned());
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let http_client = if config.has_api_credentials() {
            DeribitHttpClient::new_with_env(
                api_key.clone(),
                api_secret.clone(),
                config.base_url_http.clone(),
                config.environment,
                config.http_timeout_secs,
                config.max_retries,
                config.retry_delay_initial_ms,
                config.retry_delay_max_ms,
                proxy_url.clone(),
            )?
        } else {
            DeribitHttpClient::new(
                config.base_url_http.clone(),
                config.environment,
                config.http_timeout_secs,
                config.max_retries,
                config.retry_delay_initial_ms,
                config.retry_delay_max_ms,
                proxy_url.clone(),
            )?
        };

        let ws_client = DeribitWebSocketClient::new(
            Some(config.ws_url()),
            api_key,
            api_secret,
            config.heartbeat_interval_secs,
            config.auth_timeout_secs,
            config.environment,
            config.transport_backend,
            proxy_url,
        )?
        .with_socket_control(SocketControl::new(
            client_id,
            Some(*DERIBIT_VENUE),
            "deribit-data-streams",
        ))
        .with_book_timeouts(
            config.book_snapshot_timeout_secs,
            config.book_stale_threshold_secs,
        );

        let session_tasks = TaskGroup::new();
        let command_tasks = TaskGroup::new();

        Ok(Self {
            client_id,
            config,
            http_client,
            ws_client: Some(ws_client),
            session_established: AtomicBool::new(false),
            cancellation_token: session_tasks.cancellation_token(),
            session_tasks,
            command_tasks,
            data_sender,
            instruments: Arc::new(AtomicMap::new()),
            instruments_lock: Arc::new(Mutex::new(())),
            book_deltas_subs: Arc::new(Mutex::new(AHashMap::new())),
            mark_price_subs: Arc::new(AtomicSet::new()),
            index_price_subs: Arc::new(AtomicSet::new()),
            option_greeks_subs: Arc::new(AtomicSet::new()),
            combo_leg_trade_subs: Arc::new(AtomicMap::new()),
            clock,
        })
    }

    /// Returns a mutable reference to the WebSocket client.
    fn ws_client_mut(&mut self) -> anyhow::Result<&mut DeribitWebSocketClient> {
        self.ws_client
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))
    }

    fn spawn_command<F>(&self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Err(e) = self.command_tasks.spawn(future) {
            log::warn!("Skipping Deribit data command after shutdown began: {e}");
        }
    }

    fn spawn_request<F>(
        &self,
        description: &'static str,
        request_id: UUID4,
        request: F,
    ) -> anyhow::Result<()>
    where
        F: std::future::Future<Output = anyhow::Result<DataResponse>> + Send + 'static,
    {
        self.spawn_request_with_response(description, request_id, request, None, Ok)
    }

    fn spawn_request_with_response<T, F>(
        &self,
        description: &'static str,
        request_id: UUID4,
        request: F,
        publication_lock: Option<Arc<Mutex<()>>>,
        respond: impl FnOnce(T) -> anyhow::Result<DataResponse> + Send + 'static,
    ) -> anyhow::Result<()>
    where
        F: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        self.spawn_request_task(
            description,
            request_id,
            move |cancelled| async move {
                tokio::select! {
                    biased;
                    () = cancelled.cancelled() => Err(anyhow::anyhow!("Deribit {description} cancelled")),
                    result = request => result,
                }
            },
            publication_lock,
            respond,
        )
    }

    fn spawn_request_task<T, F>(
        &self,
        description: &'static str,
        request_id: UUID4,
        request: impl FnOnce(CancellationToken) -> F,
        publication_lock: Option<Arc<Mutex<()>>>,
        respond: impl FnOnce(T) -> anyhow::Result<DataResponse> + Send + 'static,
    ) -> anyhow::Result<()>
    where
        F: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let tasks = self.command_tasks.spawner()?;
        let cancelled = tasks.cancellation_token();
        let request = request(cancelled.clone());

        // Retain ownership until submission decides whether a dropped task owes a completion
        let completion = Arc::new(RequestCompletion {
            request_id,
            description,
            sender: self.data_sender.clone(),
            admitted: AtomicBool::new(false),
            completed: AtomicBool::new(false),
        });

        let task_completion = Arc::clone(&completion);

        tasks.spawn(async move {
            let result = request.await;

            // Serialize instrument responses with refresh updates on the same event channel
            let publication = publication_lock.as_ref().filter(|_| result.is_ok());
            let _guard = publication.map(|lock| lock.lock());

            let result = result.and_then(|value| {
                anyhow::ensure!(
                    publication.is_none() || !cancelled.is_cancelled(),
                    "Deribit {description} cancelled"
                );
                respond(value)
            });

            task_completion.complete(result);
        })?;

        completion.admitted.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn finish_tasks(&self) -> anyhow::Result<()> {
        let (session_result, command_result) = tokio::join!(
            self.session_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
            self.command_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
        );
        session_result.context("failed to finish Deribit data session tasks")?;
        command_result.context("failed to finish Deribit data command tasks")?;
        Ok(())
    }

    fn begin_command_shutdown(&self) {
        let mut book_deltas_subs = self.book_deltas_subs.lock();
        self.command_tasks.begin_shutdown();
        book_deltas_subs.clear();
    }

    async fn prepare_task_groups(&mut self) -> anyhow::Result<()> {
        if !self.session_tasks.is_open() || !self.command_tasks.is_open() {
            self.session_tasks.begin_shutdown();
            self.begin_command_shutdown();
            self.finish_tasks().await?;
            self.session_tasks
                .start_generation()
                .context("failed to start Deribit data session task generation")?;
            self.command_tasks
                .start_generation()
                .context("failed to start Deribit data command task generation")?;
            self.cancellation_token = self.session_tasks.cancellation_token();
        }

        Ok(())
    }

    async fn teardown_partial_connect(&self) -> anyhow::Result<()> {
        self.session_tasks.begin_shutdown();
        self.begin_command_shutdown();

        if let Some(ws) = self.ws_client.as_ref() {
            ws.begin_shutdown();
        }

        let mut errors = Vec::new();
        if let Some(ws) = self.ws_client.as_ref()
            && let Err(e) = ws.close().await
        {
            errors.push(format!("WebSocket shutdown failed: {e}"));
        }

        if let Err(e) = self.finish_tasks().await {
            errors.push(e.to_string());
        }

        self.session_established.store(false, Ordering::Release);

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!(errors.join("; "))
        }
    }

    /// Gets the interval from params, defaulting to Raw if authenticated.
    ///
    /// If authenticated, we prefer Raw interval for best data quality.
    /// Users can still override via params if they want 100ms or agg2.
    fn get_interval(&self, params: &Option<Params>) -> Option<DeribitUpdateInterval> {
        if let Some(interval) = params
            .as_ref()
            .and_then(|p| p.get_str("interval"))
            .and_then(|s| s.parse::<DeribitUpdateInterval>().ok())
        {
            return Some(interval);
        }

        // Default to Raw if authenticated, otherwise None (100ms default)
        if let Some(ws) = self.ws_client.as_ref()
            && ws.is_authenticated()
        {
            return Some(DeribitUpdateInterval::Raw);
        }

        None
    }

    fn subscribe_book_deltas_channel(
        &self,
        instrument_id: InstrumentId,
        channel: String,
        params: BookDeltasParams,
        command_id: UUID4,
    ) -> anyhow::Result<()> {
        let ws_client = self
            .ws_client
            .as_ref()
            .context("WebSocket client not initialized")?;

        // Wait for cached instruments to reach the WebSocket handler before queuing
        let _cache_guard = self.instruments_lock.lock();
        let mut subscriptions = self.book_deltas_subs.lock();
        if let Some(channels) = subscriptions.get_mut(&instrument_id) {
            let owner = channels
                .iter()
                .position(|subscription| subscription.owners.contains_key(&params));

            let index = owner.or_else(|| {
                channels
                    .iter()
                    .position(|subscription| subscription.channel.as_ref() == channel)
            });

            if let Some(index) = index {
                let subscription = &mut channels[index];
                if subscription.channel.as_ref() != channel
                    && !subscription.owners[&params]
                        .acquisitions
                        .contains(&command_id)
                {
                    anyhow::bail!(
                        "Conflicting Deribit book delta channels for {instrument_id}: {} and {channel} have the same unsubscribe parameters",
                        subscription.channel
                    );
                }

                return self.retain_book_deltas_subscription(
                    ws_client,
                    instrument_id,
                    subscription,
                    params,
                    command_id,
                );
            }
        }

        let channel: Arc<str> = channel.into();
        let state = self.acquire_book_deltas_subscription(ws_client, instrument_id, &channel)?;
        let mut owners = BookDeltasOwners::default();
        owners.retain(command_id);

        subscriptions
            .entry(instrument_id)
            .or_default()
            .push(BookDeltasSubscription {
                channel,
                owners: IndexMap::from([(params, owners)]),
                state,
            });

        Ok(())
    }

    fn retain_book_deltas_subscription(
        &self,
        ws_client: &DeribitWebSocketClient,
        instrument_id: InstrumentId,
        subscription: &mut BookDeltasSubscription,
        params: BookDeltasParams,
        command_id: UUID4,
    ) -> anyhow::Result<()> {
        let channel = &subscription.channel;

        match subscription.state {
            BookDeltasSubscriptionState::Failed => {
                subscription.state =
                    self.acquire_book_deltas_subscription(ws_client, instrument_id, channel)?;
            }
            BookDeltasSubscriptionState::Pending
                if self.instruments.contains_key(&instrument_id) =>
            {
                ws_client.queue_subscribe_book_deltas(channel)?;
                subscription.state = BookDeltasSubscriptionState::Acquired;
            }
            BookDeltasSubscriptionState::Acquired
                if DeribitWsChannel::requires_auth(channel)
                    && !ws_client.has_subscription_reference(channel) =>
            {
                // Failed reauthentication can drop the transport reference while owners remain
                ws_client.queue_subscribe_book_deltas(channel)?;
            }
            _ => ws_client.check_channel_auth_requirement(channel)?,
        }

        subscription
            .owners
            .entry(params)
            .or_default()
            .retain(command_id);
        Ok(())
    }

    fn acquire_book_deltas_subscription(
        &self,
        ws_client: &DeribitWebSocketClient,
        instrument_id: InstrumentId,
        channel: &Arc<str>,
    ) -> anyhow::Result<BookDeltasSubscriptionState> {
        ws_client.check_channel_auth_requirement(channel)?;

        if self.prepare_subscribe(instrument_id)? {
            self.spawn_book_deltas_subscription(ws_client.clone(), instrument_id, channel.clone())?;
            return Ok(BookDeltasSubscriptionState::Pending);
        }

        anyhow::ensure!(
            self.command_tasks.is_open(),
            "Deribit data commands are shut down"
        );
        ws_client.queue_subscribe_book_deltas(channel)?;
        Ok(BookDeltasSubscriptionState::Acquired)
    }

    fn spawn_book_deltas_subscription(
        &self,
        ws_client: DeribitWebSocketClient,
        instrument_id: InstrumentId,
        channel: Arc<str>,
    ) -> anyhow::Result<()> {
        let http_client = self.http_client.clone();
        let instruments = Arc::clone(&self.instruments);
        let instruments_lock = Arc::clone(&self.instruments_lock);
        let cancellation = self.command_tasks.cancellation_token();
        let sender = self.data_sender.clone();
        let subscriptions = Arc::clone(&self.book_deltas_subs);

        self.command_tasks.spawn(async move {
            let loaded = Self::lazy_load_instrument(
                &http_client,
                &ws_client,
                &instruments,
                instrument_id,
                &instruments_lock,
                &cancellation,
                &sender,
            )
            .await;

            // A concurrent hydration can seed this instrument before the request fails
            let _guard = loaded.is_err().then(|| instruments_lock.lock());
            let mut subscriptions = subscriptions.lock();

            let Some(channels) = subscriptions.get_mut(&instrument_id) else {
                return;
            };

            // A release and reacquisition can select the same topic during lazy loading
            let Some(subscription) = channels
                .iter_mut()
                .find(|subscription| Arc::ptr_eq(&subscription.channel, &channel))
            else {
                return;
            };

            if subscription.state != BookDeltasSubscriptionState::Pending {
                return;
            }

            let result = match loaded {
                Err(e) if !instruments.contains_key(&instrument_id) => Err(e),
                _ => ws_client
                    .queue_subscribe_book_deltas(&channel)
                    .context("failed to enqueue book deltas"),
            };

            subscription.state = match result {
                Ok(()) => BookDeltasSubscriptionState::Acquired,
                Err(e) => {
                    log::error!("Failed to subscribe to book deltas for {instrument_id}: {e}");
                    BookDeltasSubscriptionState::Failed
                }
            };
        })?;

        Ok(())
    }

    fn unsubscribe_book_deltas_channel(
        &self,
        instrument_id: InstrumentId,
        params: &BookDeltasParams,
    ) -> anyhow::Result<()> {
        let mut subscriptions = self.book_deltas_subs.lock();

        let Some(channels) = subscriptions.get_mut(&instrument_id) else {
            return Ok(());
        };

        let Some((channel_index, owner_index)) = channels
            .iter()
            .enumerate()
            .find_map(|(i, subscription)| subscription.owners.get_index_of(params).map(|j| (i, j)))
        else {
            return Ok(());
        };

        let subscription = &mut channels[channel_index];
        let (_, owners) = subscription
            .owners
            .get_index_mut(owner_index)
            .expect("owner index found");

        if owners.references > 1 {
            // Releases are anonymous, so acquisition IDs live until the selector is released
            owners.references -= 1;
            return Ok(());
        }

        if subscription.owners.len() > 1 {
            subscription.owners.swap_remove_index(owner_index);
            return Ok(());
        }

        if subscription.state == BookDeltasSubscriptionState::Acquired {
            let ws_client = self
                .ws_client
                .as_ref()
                .context("WebSocket client not initialized")?;
            ws_client.queue_unsubscribe(vec![subscription.channel.to_string()])?;
        }

        channels.swap_remove(channel_index);

        if channels.is_empty() {
            subscriptions.remove(&instrument_id);
        }

        Ok(())
    }

    /// Spawns a task to process WebSocket messages.
    fn spawn_stream_task(
        &self,
        stream: impl futures_util::Stream<Item = NautilusWsMessage> + Send + 'static,
    ) -> anyhow::Result<()> {
        let data_sender = self.data_sender.clone();
        let instruments = Arc::clone(&self.instruments);
        let cancellation = self.cancellation_token.clone();

        let future = async move {
            tokio::pin!(stream);

            loop {
                tokio::select! {
                    maybe_msg = stream.next() => {
                        match maybe_msg {
                            Some(msg) => Self::handle_ws_message(msg, &data_sender, &instruments),
                            None => {
                                log::debug!("WebSocket stream ended");
                                break;
                            }
                        }
                    }
                    () = cancellation.cancelled() => {
                        log::debug!("WebSocket stream task cancelled");
                        break;
                    }
                }
            }
        };

        self.session_tasks
            .spawn(future)
            .context("failed to register Deribit WebSocket stream task")?;
        Ok(())
    }

    /// Spawns a task that refreshes instruments for the configured product types.
    fn spawn_instrument_refresh(&self) -> anyhow::Result<()> {
        if let Some(future) = self.instrument_refresh() {
            self.session_tasks
                .spawn(future)
                .context("failed to register Deribit instrument refresh task")?;
        }

        Ok(())
    }

    fn instrument_refresh(&self) -> Option<impl Future<Output = ()> + Send + 'static> {
        let minutes = self.config.update_instruments_interval_mins;
        if minutes == 0 {
            return None;
        }

        let product_types = if self.config.product_types.is_empty() {
            vec![DeribitProductType::Future]
        } else {
            self.config.product_types.clone()
        };

        let interval = Duration::from_secs(minutes.saturating_mul(60));
        let cancellation = self.cancellation_token.clone();
        let http_client = self.http_client.clone();
        let ws_client = self.ws_client.clone();
        let instruments = Arc::clone(&self.instruments);
        let instruments_lock = Arc::clone(&self.instruments_lock);
        let sender = self.data_sender.clone();

        Some(async move {
            loop {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => break,
                    () = tokio::time::sleep(interval) => {}
                }

                for product_type in &product_types {
                    let result = tokio::select! {
                        biased;
                        () = cancellation.cancelled() => return,
                        result = http_client.request_instruments(DeribitCurrency::ANY, Some(*product_type)) => result,
                    };

                    match result {
                        Ok(fetched) => cache_instruments(
                            fetched,
                            &instruments,
                            &http_client,
                            ws_client.as_ref(),
                            &sender,
                            &cancellation,
                            &instruments_lock,
                        ),
                        Err(e) => {
                            log::warn!("Failed to refresh instruments for {product_type:?}: {e}");
                        }
                    }
                }
            }
        })
    }

    /// Handles incoming WebSocket messages.
    fn handle_ws_message(
        message: NautilusWsMessage,
        sender: &EventSender<DataEvent>,
        instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    ) {
        match message {
            NautilusWsMessage::Data(payloads) => {
                for data in payloads {
                    Self::send_data(sender, data);
                }
            }
            NautilusWsMessage::Deltas(deltas) => {
                Self::send_data(sender, Data::BookDeltas(Box::new(deltas)));
            }
            NautilusWsMessage::Instrument(instrument) => {
                let instrument_any = *instrument;
                instruments.insert(instrument_any.id(), instrument_any.clone());

                if let Err(e) = sender.send(DataEvent::Data(instrument_any.into())) {
                    log::warn!("Failed to send instrument update: {e}");
                }
            }
            NautilusWsMessage::OptionGreeks(greeks) => {
                if let Err(e) = sender.send(DataEvent::Data(Data::OptionGreeks(greeks))) {
                    log::error!("Failed to send option greeks: {e}");
                }
            }
            NautilusWsMessage::Error(e) => {
                log::warn!("WebSocket error: {e:?}");
            }
            NautilusWsMessage::Raw(value) => {
                log::debug!("Unhandled raw message: {value}");
            }
            NautilusWsMessage::Reconnected => {
                log::info!("WebSocket reconnected");
            }
            NautilusWsMessage::Authenticated(auth) => {
                log::debug!("WebSocket authenticated: expires_in={}s", auth.expires_in);
            }
            NautilusWsMessage::FundingRates(funding_rates) => {
                for funding_rate in funding_rates {
                    if let Err(e) = sender.send(DataEvent::Data(Data::FundingRate(funding_rate))) {
                        log::error!("Failed to send funding rate: {e}");
                    }
                }
            }
            NautilusWsMessage::InstrumentStatus(status) => {
                if let Err(e) = sender.send(DataEvent::Data(Data::InstrumentStatus(status))) {
                    log::error!("Failed to send instrument status event: {e}");
                }
            }
            NautilusWsMessage::OrderStatusReports(reports) => {
                log::warn!(
                    "Data client received OrderStatusReports message (should be handled by execution client): {} reports",
                    reports.len()
                );
            }
            NautilusWsMessage::FillReports(reports) => {
                log::warn!(
                    "Data client received FillReports message (should be handled by execution client): {} reports",
                    reports.len()
                );
            }
            NautilusWsMessage::OrderFilled(order) => {
                log::warn!(
                    "Data client received OrderFilled message (should be handled by execution client): {order:?}"
                );
            }
            NautilusWsMessage::OrderRejected(order) => {
                log::warn!(
                    "Data client received OrderRejected message (should be handled by execution client): {order:?}"
                );
            }
            NautilusWsMessage::OrderAccepted(order) => {
                log::warn!(
                    "Data client received OrderAccepted message (should be handled by execution client): {order:?}"
                );
            }
            NautilusWsMessage::OrderCanceled(order) => {
                log::warn!(
                    "Data client received OrderCanceled message (should be handled by execution client): {order:?}"
                );
            }
            NautilusWsMessage::OrderExpired(order) => {
                log::warn!(
                    "Data client received OrderExpired message (should be handled by execution client): {order:?}"
                );
            }
            NautilusWsMessage::OrderUpdated(order) => {
                log::warn!(
                    "Data client received OrderUpdated message (should be handled by execution client): {order:?}"
                );
            }
            NautilusWsMessage::OrderModifyDenied(order) => {
                log::warn!("Data client received order modify denial: {order:?}");
            }
            NautilusWsMessage::OrderCancelDenied(order) => {
                log::warn!("Data client received order cancel denial: {order:?}");
            }
            NautilusWsMessage::OrderCancelRejected(order) => {
                log::warn!(
                    "Data client received OrderCancelRejected message (should be handled by execution client): {order:?}"
                );
            }
            NautilusWsMessage::OrderModifyRejected(order) => {
                log::warn!(
                    "Data client received OrderModifyRejected message (should be handled by execution client): {order:?}"
                );
            }
            NautilusWsMessage::AccountState(state) => {
                log::warn!(
                    "Data client received AccountState message (should be handled by execution client): {state:?}"
                );
            }
            NautilusWsMessage::AuthenticationFailed(reason) => {
                log::error!("Authentication failed in data client: {reason}");
            }
        }
    }

    /// Sends data to the data channel.
    fn send_data(sender: &EventSender<DataEvent>, data: Data) {
        if let Err(e) = sender.send(DataEvent::Data(data)) {
            log::error!("Failed to send data: {e}");
        }
    }

    // Returns whether a subscribe should lazy-load the instrument before sending,
    // erroring up front when the instrument is missing and the flag is disabled
    // (so the WebSocket handler does not silently drop later frames).
    fn prepare_subscribe(&self, instrument_id: InstrumentId) -> anyhow::Result<bool> {
        if self.instruments.contains_key(&instrument_id) {
            return Ok(false);
        }

        if !self.config.auto_load_missing_instruments {
            anyhow::bail!(
                "Instrument {instrument_id} not found and `auto_load_missing_instruments` is disabled"
            );
        }

        Ok(true)
    }

    fn validate_public_trades(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        if let Some(instrument) = self.instruments.get_cloned(&instrument_id) {
            capabilities::validate_public_trades(&instrument)?;
        }

        Ok(())
    }

    // Fetches an instrument over HTTP and seeds the local, HTTP, and WebSocket caches.
    async fn lazy_load_instrument(
        http_client: &DeribitHttpClient,
        ws: &DeribitWebSocketClient,
        instruments: &AtomicMap<InstrumentId, InstrumentAny>,
        instrument_id: InstrumentId,
        instruments_lock: &Mutex<()>,
        cancellation: &CancellationToken,
        sender: &EventSender<DataEvent>,
    ) -> anyhow::Result<()> {
        let instrument = http_client
            .request_instrument(instrument_id)
            .await
            .with_context(|| format!("failed to lazy-load instrument {instrument_id}"))?;
        let _guard = instruments_lock.lock();

        anyhow::ensure!(
            !cancellation.is_cancelled(),
            "Instrument hydration cancelled"
        );
        let accepted =
            cache_fetched_instruments(&mut [instrument], instruments, http_client, Some(ws), true);
        publish_instruments(accepted, sender);
        Ok(())
    }

    fn subscribe_combo_legs(params: &Option<Params>) -> bool {
        params
            .as_ref()
            .and_then(|params| params.get_bool("subscribe_combo_legs"))
            .unwrap_or(false)
    }

    fn book_summary_metadata_currency(data_type: &DataType) -> anyhow::Result<String> {
        data_type
            .metadata()
            .and_then(|m| m.get("currency"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_uppercase)
            .ok_or_else(|| {
                anyhow::anyhow!("DeribitBookSummary requests require metadata['currency']")
            })
    }

    fn book_summary_metadata_kind(data_type: &DataType) -> Option<String> {
        data_type
            .metadata()
            .and_then(|m| m.get("kind"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase)
    }

    fn book_summary_data_type(currency: &str, kind: &str) -> DataType {
        let metadata = Params::new(
            [
                (
                    "currency".to_string(),
                    serde_json::Value::String(currency.to_string()),
                ),
                (
                    "kind".to_string(),
                    serde_json::Value::String(kind.to_string()),
                ),
            ]
            .into(),
        );

        DataType::new(
            Self::BOOK_SUMMARY_TYPE_NAME,
            Some(metadata),
            Some(format!("{currency}:{kind}")),
        )
    }

    fn combo_leg_trade_ids(
        instruments: &AtomicMap<InstrumentId, InstrumentAny>,
        instrument_id: InstrumentId,
    ) -> Vec<InstrumentId> {
        let Some(instrument) = instruments.get_cloned(&instrument_id) else {
            log::warn!("Cannot expand Deribit combo legs for missing instrument {instrument_id}");
            return Vec::new();
        };

        let info = match instrument {
            InstrumentAny::CryptoOptionSpread(spread) => spread.info,
            InstrumentAny::CryptoFuturesSpread(spread) => spread.info,
            _ => return Vec::new(),
        };

        let Some(info) = info else {
            return Vec::new();
        };

        let Some(legs) = info
            .get("deribit_combo_legs")
            .and_then(serde_json::Value::as_array)
        else {
            return Vec::new();
        };

        let mut leg_ids = Vec::new();
        let mut seen = AHashSet::new();

        for leg in legs {
            let Some(leg_id_str) = leg.get("instrument_id").and_then(serde_json::Value::as_str)
            else {
                continue;
            };

            match InstrumentId::from_as_ref(leg_id_str) {
                Ok(leg_id) if leg_id != instrument_id && seen.insert(leg_id) => {
                    leg_ids.push(leg_id);
                }
                Ok(_) => {}
                Err(e) => {
                    log::warn!(
                        "Skipping invalid Deribit combo leg instrument ID {leg_id_str}: {e}"
                    );
                }
            }
        }

        leg_ids
    }

    fn track_combo_leg_trade_subs(
        subscriptions: &AtomicMap<InstrumentId, AHashMap<InstrumentId, usize>>,
        instrument_id: InstrumentId,
        leg_ids: &[InstrumentId],
    ) {
        if leg_ids.is_empty() {
            return;
        }

        subscriptions.rcu(|subscriptions| {
            let counts = subscriptions.entry(instrument_id).or_default();
            for leg_id in leg_ids {
                counts
                    .entry(*leg_id)
                    .and_modify(|count| *count += 1)
                    .or_insert(1);
            }
        });
    }

    fn combo_leg_trade_unsubs(
        subscriptions: &AtomicMap<InstrumentId, AHashMap<InstrumentId, usize>>,
        instrument_id: InstrumentId,
    ) -> Vec<InstrumentId> {
        let mut leg_ids = Vec::new();

        subscriptions.rcu(|subscriptions| {
            let remove_instrument = if let Some(counts) = subscriptions.get_mut(&instrument_id) {
                leg_ids = counts.keys().copied().collect();
                counts.retain(|_, count| {
                    if *count > 1 {
                        *count -= 1;
                        true
                    } else {
                        false
                    }
                });

                counts.is_empty()
            } else {
                leg_ids.clear();
                false
            };

            if remove_instrument {
                subscriptions.remove(&instrument_id);
            }
        });

        leg_ids
    }

    async fn load_data_instruments(&self) -> anyhow::Result<Vec<InstrumentAny>> {
        let product_types = if self.config.product_types.is_empty() {
            vec![DeribitProductType::Future]
        } else {
            self.config.product_types.clone()
        };

        let mut all_instruments = Vec::new();

        for product_type in &product_types {
            let fetched = self
                .http_client
                .request_instruments(DeribitCurrency::ANY, Some(*product_type))
                .await
                .with_context(|| format!("failed to request instruments for {product_type:?}"))?;
            all_instruments.extend(fetched);
        }

        let fetched_ids: AHashSet<_> = all_instruments.iter().map(Instrument::id).collect();
        let missing_ids: Vec<_> = self
            .config
            .load_ids
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .copied()
            .filter(|id| !fetched_ids.contains(id))
            .collect();
        let required = self
            .http_client
            .request_uncached_instruments(&missing_ids)
            .await
            .context("failed to load reconciliation instruments")?;
        all_instruments.extend(required);
        self.append_cached_load_ids(&mut all_instruments);
        log::debug!(
            "Cached instruments: client_id={}, total={}",
            self.client_id,
            all_instruments.len()
        );
        Ok(all_instruments)
    }

    fn append_cached_load_ids(&self, instruments: &mut Vec<InstrumentAny>) {
        let Some(load_ids) = self
            .config
            .load_ids
            .as_deref()
            .filter(|ids| !ids.is_empty())
        else {
            return;
        };

        let mut cached = Vec::new();

        for instrument_id in load_ids {
            if instruments
                .iter()
                .any(|instrument| instrument.id() == *instrument_id)
            {
                continue;
            }

            let Some(instrument) = self
                .http_client
                .get_instrument(&instrument_id.symbol.inner())
            else {
                continue;
            };

            if instrument.id() == *instrument_id {
                cached.push(instrument);
            }
        }

        instruments.extend(cached);
    }
}

#[async_trait(?Send)]
impl DataClient for DeribitDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        Some(*DERIBIT_VENUE)
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Starting data client: client_id={}, environment={}",
            self.client_id,
            self.config.environment
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::info!("Stopping data client: {}", self.client_id);
        self.session_tasks.begin_shutdown();
        let _guard = self.instruments_lock.lock();
        self.begin_command_shutdown();

        if let Some(ws) = self.ws_client.as_ref() {
            ws.begin_shutdown();
        }

        self.session_established.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        log::info!("Resetting data client: {}", self.client_id);
        self.session_tasks.begin_shutdown();
        self.begin_command_shutdown();

        if let Some(ws) = self.ws_client.as_ref() {
            ws.begin_shutdown();
        }

        self.session_established.store(false, Ordering::Relaxed);

        {
            let _guard = self.instruments_lock.lock();
            self.instruments.store(AHashMap::new());
        }

        self.combo_leg_trade_subs.store(AHashMap::new());
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        log::debug!("Disposing data client: {}", self.client_id);
        self.stop()
    }

    fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::Acquire)
            && self
                .ws_client
                .as_ref()
                .is_some_and(DeribitWebSocketClient::is_session_ready)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.session_established.load(Ordering::Acquire)
            && self.session_tasks.is_open()
            && self.command_tasks.is_open()
        {
            let Some(ws_client) = self.ws_client.as_ref() else {
                anyhow::bail!("WebSocket client not initialized");
            };

            return ws_client
                .await_session_ready()
                .await
                .context("WebSocket failed to become ready");
        }

        self.prepare_task_groups().await?;
        self.book_deltas_subs.lock().clear();
        let cancellation_token = self.cancellation_token.clone();
        let ws_client = self.ws_client.clone();

        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.command_tasks], move || {
                cancellation_token.cancel();

                if let Some(ws) = ws_client {
                    ws.begin_shutdown();
                }
            });

        register_deribit_custom_data();

        let mut all_instruments = self.load_data_instruments().await?;

        {
            let _guard = self.instruments_lock.lock();
            let accepted = cache_fetched_instruments(
                &mut all_instruments,
                &self.instruments,
                &self.http_client,
                self.ws_client.as_ref(),
                true,
            );
            publish_instruments(accepted, &self.data_sender);
        }

        // Restore the stream subscription filters before connecting
        let mark_price_subs = self.mark_price_subs.clone();
        let index_price_subs = self.index_price_subs.clone();
        let option_greeks_subs = self.option_greeks_subs.clone();

        let session_result = async {
            let ws_client = self.ws_client_mut()?;
            ws_client.set_mark_price_subs(mark_price_subs);
            ws_client.set_index_price_subs(index_price_subs);
            ws_client.set_option_greeks_subs(option_greeks_subs);
            ws_client
                .connect()
                .await
                .context("failed to connect WebSocket")?;
            ws_client
                .wait_until_active(TRANSPORT_ACTIVE_TIMEOUT_SECS)
                .await
                .context("WebSocket failed to become active")?;

            // Authenticate if credentials are configured (required for raw streams)
            if ws_client.has_credentials() {
                ws_client
                    .authenticate_session(DERIBIT_DATA_SESSION_NAME)
                    .await
                    .context("failed to authenticate WebSocket")?;
                log_debug!("WebSocket authenticated");
            }

            let stream = ws_client.stream()?;
            self.spawn_stream_task(stream)?;
            self.spawn_instrument_refresh()?;
            self.ws_client_mut()?.await_session_ready().await?;

            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Deribit data startup teardown failed: {teardown_error}"
                )));
            }

            return Err(e);
        }

        self.session_established.store(true, Ordering::Release);
        setup_guard.disarm();
        log_info!("Connected ({})", self.config.environment);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.teardown_partial_connect().await?;

        log_info!("Disconnected");
        Ok(())
    }

    fn subscribe_instruments(&mut self, cmd: SubscribeInstruments) -> anyhow::Result<()> {
        // Extract kind and currency from params, defaulting to "any.any" (all instruments)
        let kind = cmd
            .params
            .as_ref()
            .and_then(|p| p.get_str("kind"))
            .unwrap_or("any")
            .to_string();
        let currency = cmd
            .params
            .as_ref()
            .and_then(|p| p.get_str("currency"))
            .unwrap_or("any")
            .to_string();

        let ws = self
            .ws_client
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
            .clone();

        log::debug!("Subscribing to instrument state changes for {kind}.{currency}");

        self.spawn_command(async move {
            if let Err(e) = ws.subscribe_instrument_status(&kind, &currency).await {
                log::error!("Failed to subscribe to instrument status for {kind}.{currency}: {e}");
            }
        });

        Ok(())
    }

    fn subscribe_instrument(&mut self, cmd: SubscribeInstrument) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            // Check if instrument is in cache (should be from connect())
            if !self.instruments.contains_key(&instrument_id) {
                log::warn!(
                    "Instrument {instrument_id} not in cache - it may have been created after connect()"
                );
            }

            // Determine kind and currency from instrument_id
            let (kind, currency) = parse_instrument_kind_currency(&instrument_id);

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();

            log::debug!(
                "Subscribing to instrument state for {instrument_id} (channel: {kind}.{currency})"
            );

            // Subscribe to broader kind/currency channel (filter in handler)
            self.spawn_command(async move {
                if let Err(e) = ws.subscribe_instrument_status(&kind, &currency).await {
                    log::error!(
                        "Failed to subscribe to instrument status for {instrument_id}: {e}"
                    );
                }
            });

            Ok(())
        })
    }

    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        anyhow::ensure!(
            cmd.book_type == BookType::L2_MBP,
            "Deribit only supports L2_MBP order book deltas"
        );

        let params = BookDeltasParams::parse(cmd.params.as_ref())?;
        let depth = book_deltas_depth(&cmd, params.depth.as_ref())?;
        let interval = params
            .interval
            .unwrap_or_else(|| self.get_interval(&None).unwrap_or_default());

        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let channel = if interval == DeribitUpdateInterval::Raw {
                DeribitWsChannel::Book.format_channel(instrument_id.symbol.as_str(), Some(interval))
            } else {
                let group = params
                    .group
                    .as_ref()
                    .and_then(Value::as_str)
                    .unwrap_or(DERIBIT_BOOK_DEFAULT_GROUP);
                grouped_book_channel(instrument_id, group, depth, Some(interval))
            };

            self.subscribe_book_deltas_channel(
                instrument_id,
                channel,
                params.clone(),
                cmd.command_id,
            )
        })
    }

    fn subscribe_book_depth(&mut self, cmd: SubscribeBookDepth) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            if cmd.book_type != BookType::L2_MBP {
                anyhow::bail!("Deribit only supports L2_MBP order book depth");
            }

            let needs_load = self.prepare_subscribe(instrument_id)?;

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let http_client = self.http_client.clone();
            let instruments = Arc::clone(&self.instruments);
            let instruments_lock = Arc::clone(&self.instruments_lock);
            let cancellation = self.command_tasks.cancellation_token();
            let sender = self.data_sender.clone();
            let interval = self.get_interval(&cmd.params);
            let group = cmd
                .params
                .as_ref()
                .and_then(|p| p.get_str("group"))
                .unwrap_or(DERIBIT_BOOK_DEFAULT_GROUP)
                .to_string();

            log::debug!(
                "Subscribing to book depth for {} (group: {}, interval: {}, book_type: {:?})",
                instrument_id,
                group,
                interval.map_or("100ms (default)".to_string(), |i| i.to_string()),
                cmd.book_type
            );

            self.spawn_command(async move {
                if needs_load
                    && let Err(e) = Self::lazy_load_instrument(
                        &http_client,
                        &ws,
                        &instruments,
                        instrument_id,
                        &instruments_lock,
                        &cancellation,
                        &sender,
                    )
                    .await
                {
                    log::error!("Lazy-load failed for {instrument_id} (book depth): {e}");
                    return;
                }

                if let Err(e) = ws
                    .subscribe_book_depth(instrument_id, &group, interval)
                    .await
                {
                    log::error!("Failed to subscribe to book depth for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn subscribe_quotes(&mut self, cmd: SubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            let command_id = cmd.command_id;
            let needs_load = self.prepare_subscribe(instrument_id)?;

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let http_client = self.http_client.clone();
            let instruments = Arc::clone(&self.instruments);
            let instruments_lock = Arc::clone(&self.instruments_lock);
            let cancellation = self.command_tasks.cancellation_token();
            let sender = self.data_sender.clone();

            self.spawn_command(async move {
                if needs_load
                    && let Err(e) =
                        Self::lazy_load_instrument(&http_client, &ws, &instruments, instrument_id, &instruments_lock, &cancellation, &sender).await
                {
                    log::error!(
                        "Lazy-load failed for {instrument_id} (quotes, command_id={command_id}): {e}"
                    );
                    return;
                }

                if let Err(e) = ws.subscribe_quotes(instrument_id).await {
                    log::error!("Failed to subscribe to quotes for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.subscribe_trades_member(instrument_id, &cmd)
        })
    }

    fn subscribe_mark_prices(&mut self, cmd: SubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            let needs_load = self.prepare_subscribe(instrument_id)?;

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let http_client = self.http_client.clone();
            let instruments = Arc::clone(&self.instruments);
            let instruments_lock = Arc::clone(&self.instruments_lock);
            let cancellation = self.command_tasks.cancellation_token();
            let sender = self.data_sender.clone();
            let interval = self.get_interval(&cmd.params);

            // Track subscription so handler gates MarkPriceUpdate emission
            self.mark_price_subs.insert(instrument_id);

            log::debug!(
                "Subscribing to mark prices for {} (via ticker channel, interval: {})",
                instrument_id,
                interval.map_or("100ms (default)".to_string(), |i| i.to_string())
            );

            self.spawn_command(async move {
                if needs_load
                    && let Err(e) = Self::lazy_load_instrument(
                        &http_client,
                        &ws,
                        &instruments,
                        instrument_id,
                        &instruments_lock,
                        &cancellation,
                        &sender,
                    )
                    .await
                {
                    log::error!("Lazy-load failed for {instrument_id} (mark prices): {e}");
                    return;
                }

                if let Err(e) = ws.subscribe_ticker(instrument_id, interval).await {
                    log::error!("Failed to subscribe to mark prices for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            let needs_load = self.prepare_subscribe(instrument_id)?;

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let http_client = self.http_client.clone();
            let instruments = Arc::clone(&self.instruments);
            let instruments_lock = Arc::clone(&self.instruments_lock);
            let cancellation = self.command_tasks.cancellation_token();
            let sender = self.data_sender.clone();
            let interval = self.get_interval(&cmd.params);

            // Track subscription so handler gates IndexPriceUpdate emission
            self.index_price_subs.insert(instrument_id);

            log::debug!(
                "Subscribing to index prices for {} (via ticker channel, interval: {})",
                instrument_id,
                interval.map_or("100ms (default)".to_string(), |i| i.to_string())
            );

            self.spawn_command(async move {
                if needs_load
                    && let Err(e) = Self::lazy_load_instrument(
                        &http_client,
                        &ws,
                        &instruments,
                        instrument_id,
                        &instruments_lock,
                        &cancellation,
                        &sender,
                    )
                    .await
                {
                    log::error!("Lazy-load failed for {instrument_id} (index prices): {e}");
                    return;
                }

                if let Err(e) = ws.subscribe_ticker(instrument_id, interval).await {
                    log::error!("Failed to subscribe to index prices for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn subscribe_bars(&mut self, cmd: SubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            ensure_supported_bar_price_type(bar_type)?;

            let instrument_id = bar_type.instrument_id();
            self.validate_public_trades(instrument_id)?;
            let needs_load = self.prepare_subscribe(instrument_id)?;

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let http_client = self.http_client.clone();
            let instruments = Arc::clone(&self.instruments);
            let instruments_lock = Arc::clone(&self.instruments_lock);
            let cancellation = self.command_tasks.cancellation_token();
            let sender = self.data_sender.clone();
            let resolution = bar_spec_to_resolution(&bar_type);

            self.spawn_command(async move {
                if needs_load
                    && let Err(e) = Self::lazy_load_instrument(
                        &http_client,
                        &ws,
                        &instruments,
                        instrument_id,
                        &instruments_lock,
                        &cancellation,
                        &sender,
                    )
                    .await
                {
                    log::error!("Lazy-load failed for {instrument_id} (bars): {e}");
                    return;
                }

                if let Err(e) = ws.subscribe_chart(instrument_id, &resolution).await {
                    log::error!("Failed to subscribe to bars for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn subscribe_funding_rates(&mut self, cmd: SubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            let command_id = cmd.command_id;
            let needs_load = self.prepare_subscribe(instrument_id)?;

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let http_client = self.http_client.clone();
            let instruments = Arc::clone(&self.instruments);
            let instruments_lock = Arc::clone(&self.instruments_lock);
            let cancellation = self.command_tasks.cancellation_token();
            let sender = self.data_sender.clone();
            let interval = self.get_interval(&cmd.params);

            log::debug!(
                "Subscribing to funding rates for {} (perpetual channel, interval: {})",
                instrument_id,
                interval.map_or("100ms (default)".to_string(), |i| i.to_string())
            );

            self.spawn_command(async move {
                if needs_load
                    && let Err(e) =
                        Self::lazy_load_instrument(&http_client, &ws, &instruments, instrument_id, &instruments_lock, &cancellation, &sender).await
                {
                    log::error!("Lazy-load failed for {instrument_id} (funding rates): {e}");
                    return;
                }

                // Funding rates only apply to perpetual contracts; check after any lazy-load
                let is_perpetual = instruments
                    .load()
                    .get(&instrument_id)
                    .is_some_and(|inst| matches!(inst, InstrumentAny::CryptoPerpetual(_)));

                if !is_perpetual {
                    log::warn!(
                        "Funding rates subscription rejected for {instrument_id} (command_id={command_id}): only available for perpetual instruments"
                    );
                    return;
                }

                if let Err(e) = ws
                    .subscribe_perpetual_interests_rates_updates(instrument_id, interval)
                    .await
                {
                    log::error!("Failed to subscribe to funding rates for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn subscribe_instrument_status(
        &mut self,
        cmd: SubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let (kind, currency) = parse_instrument_kind_currency(&instrument_id);

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();

            log::debug!("Subscribing to instrument status for {instrument_id} ({kind}.{currency})");

            self.spawn_command(async move {
                if let Err(e) = ws.subscribe_instrument_status(&kind, &currency).await {
                    log::error!(
                        "Failed to subscribe to instrument status for {instrument_id}: {e}"
                    );
                }
            });

            Ok(())
        })
    }

    fn subscribe_option_greeks(&mut self, cmd: SubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            let needs_load = self.prepare_subscribe(instrument_id)?;

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let http_client = self.http_client.clone();
            let instruments = Arc::clone(&self.instruments);
            let instruments_lock = Arc::clone(&self.instruments_lock);
            let cancellation = self.command_tasks.cancellation_token();
            let sender = self.data_sender.clone();
            let interval = self.get_interval(&cmd.params);

            // Track subscription so handler gates OptionGreeks emission
            self.option_greeks_subs.insert(instrument_id);

            log::debug!(
                "Subscribing to option greeks for {} (via ticker channel, interval: {})",
                instrument_id,
                interval.map_or("100ms (default)".to_string(), |i| i.to_string())
            );

            self.spawn_command(async move {
                if needs_load
                    && let Err(e) = Self::lazy_load_instrument(
                        &http_client,
                        &ws,
                        &instruments,
                        instrument_id,
                        &instruments_lock,
                        &cancellation,
                        &sender,
                    )
                    .await
                {
                    log::error!("Lazy-load failed for {instrument_id} (option greeks): {e}");
                    return;
                }

                if let Err(e) = ws.subscribe_ticker(instrument_id, interval).await {
                    log::error!("Failed to subscribe to option greeks for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn subscribe(&mut self, cmd: SubscribeCustomData) -> anyhow::Result<()> {
        let data_type = cmd.data_type.type_name();
        if data_type != "DeribitVolatilityIndex" {
            log::warn!("Unsupported custom data subscription: {data_type}");
            return Ok(());
        }

        let Some(index_name) = cmd
            .data_type
            .metadata()
            .as_ref()
            .and_then(|m| m.get("index_name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
        else {
            log::warn!(
                "Rejected Deribit volatility index subscription: missing required metadata `index_name`"
            );
            return Ok(());
        };

        log::debug!("Subscribing to Deribit volatility index: {index_name}");

        let ws = self
            .ws_client
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
            .clone();

        self.spawn_command(async move {
            if let Err(e) = ws.subscribe_volatility_index(&index_name).await {
                log::error!("Failed to subscribe to volatility index {index_name}: {e}");
            }
        });

        Ok(())
    }

    fn unsubscribe_instrument_status(
        &mut self,
        cmd: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let (kind, currency) = parse_instrument_kind_currency(&instrument_id);

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();

            log::debug!(
                "Unsubscribing from instrument status for {instrument_id} ({kind}.{currency})"
            );

            self.spawn_command(async move {
                if let Err(e) = ws.unsubscribe_instrument_status(&kind, &currency).await {
                    log::error!(
                        "Failed to unsubscribe from instrument status for {instrument_id}: {e}"
                    );
                }
            });

            Ok(())
        })
    }

    fn unsubscribe_instruments(&mut self, cmd: &UnsubscribeInstruments) -> anyhow::Result<()> {
        let kind = cmd
            .params
            .as_ref()
            .and_then(|p| p.get_str("kind"))
            .unwrap_or("any")
            .to_string();
        let currency = cmd
            .params
            .as_ref()
            .and_then(|p| p.get_str("currency"))
            .unwrap_or("any")
            .to_string();

        let ws = self
            .ws_client
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
            .clone();

        log::debug!("Unsubscribing from instrument state changes for {kind}.{currency}");

        self.spawn_command(async move {
            if let Err(e) = ws.unsubscribe_instrument_status(&kind, &currency).await {
                log::error!(
                    "Failed to unsubscribe from instrument status for {kind}.{currency}: {e}"
                );
            }
        });

        Ok(())
    }

    fn unsubscribe_instrument(&mut self, cmd: &UnsubscribeInstrument) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            // Determine kind and currency from instrument_id
            let (kind, currency) = parse_instrument_kind_currency(&instrument_id);

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();

            log::debug!(
                "Unsubscribing from instrument state for {instrument_id} (channel: {kind}.{currency})"
            );

            self.spawn_command(async move {
                if let Err(e) = ws.unsubscribe_instrument_status(&kind, &currency).await {
                    log::error!(
                        "Failed to unsubscribe from instrument status for {instrument_id}: {e}"
                    );
                }
            });

            Ok(())
        })
    }

    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        let params = BookDeltasParams::parse(cmd.params.as_ref())?;
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.unsubscribe_book_deltas_channel(instrument_id, &params)
        })
    }

    fn unsubscribe_book_depth(&mut self, cmd: &UnsubscribeBookDepth) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = &cmd.with_instrument_ids(instrument_id);
            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let interval = self.get_interval(&cmd.params);
            let group = cmd
                .params
                .as_ref()
                .and_then(|p| p.get_str("group"))
                .unwrap_or(DERIBIT_BOOK_DEFAULT_GROUP)
                .to_string();

            log::debug!(
                "Unsubscribing from book depth for {} (group: {}, interval: {})",
                instrument_id,
                group,
                interval.map_or("100ms (default)".to_string(), |i| i.to_string())
            );

            self.spawn_command(async move {
                if let Err(e) = ws
                    .unsubscribe_book_depth(instrument_id, &group, interval)
                    .await
                {
                    log::error!("Failed to unsubscribe from book depth for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();

            self.spawn_command(async move {
                if let Err(e) = ws.unsubscribe_quotes(instrument_id).await {
                    log::error!("Failed to unsubscribe from quotes for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = &cmd.with_instrument_ids(instrument_id);
            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let command_id = cmd.command_id;
            let interval = self.get_interval(&cmd.params);
            let mut subscription_ids = vec![instrument_id];
            subscription_ids.extend(Self::combo_leg_trade_unsubs(
                &self.combo_leg_trade_subs,
                instrument_id,
            ));
            let subscription_count = subscription_ids.len();

            log::debug!(
                "Unsubscribing from trades for {} instruments from {} (interval: {})",
                subscription_ids.len(),
                instrument_id,
                interval.map_or("100ms (default)".to_string(), |i| i.to_string())
            );

            self.spawn_command(async move {
                for subscription_id in subscription_ids {
                    if let Err(e) = ws.unsubscribe_trades(subscription_id, interval).await {
                        log::error!("Failed to unsubscribe from trades for {subscription_id}: {e}");
                    }
                }

                log::debug!(
                    "Processed trade unsubscription batch: command_id={command_id}, requests={subscription_count}, instrument={instrument_id}"
                );
            });

            Ok(())
        })
    }

    fn unsubscribe_mark_prices(&mut self, cmd: &UnsubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = &cmd.with_instrument_ids(instrument_id);
            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let interval = self.get_interval(&cmd.params);

            // Remove subscription tracking so handler stops emitting MarkPriceUpdate
            self.mark_price_subs.remove(&instrument_id);

            log::debug!(
                "Unsubscribing from mark prices for {} (via ticker channel, interval: {})",
                instrument_id,
                interval.map_or("100ms (default)".to_string(), |i| i.to_string())
            );

            self.spawn_command(async move {
                if let Err(e) = ws.unsubscribe_ticker(instrument_id, interval).await {
                    log::error!("Failed to unsubscribe from mark prices for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn unsubscribe_index_prices(&mut self, cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = &cmd.with_instrument_ids(instrument_id);
            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let interval = self.get_interval(&cmd.params);

            // Remove subscription tracking so handler stops emitting IndexPriceUpdate
            self.index_price_subs.remove(&instrument_id);

            log::debug!(
                "Unsubscribing from index prices for {} (via ticker channel, interval: {})",
                instrument_id,
                interval.map_or("100ms (default)".to_string(), |i| i.to_string())
            );

            self.spawn_command(async move {
                if let Err(e) = ws.unsubscribe_ticker(instrument_id, interval).await {
                    log::error!("Failed to unsubscribe from index prices for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            ensure_supported_bar_price_type(bar_type)?;

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let instrument_id = bar_type.instrument_id();
            let resolution = bar_spec_to_resolution(&bar_type);
            self.spawn_command(async move {
                if let Err(e) = ws.unsubscribe_chart(instrument_id, &resolution).await {
                    log::error!("Failed to unsubscribe from bars for {instrument_id}: {e}");
                }
            });

            Ok(())
        })
    }

    fn unsubscribe_funding_rates(&mut self, cmd: &UnsubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = &cmd.with_instrument_ids(instrument_id);
            // Validate instrument is a perpetual - funding rates only apply to perpetual contracts
            let is_perpetual = self
                .instruments
                .load()
                .get(&instrument_id)
                .is_some_and(|inst| matches!(inst, InstrumentAny::CryptoPerpetual(_)));

            if !is_perpetual {
                log::warn!(
                    "Funding rates unsubscription rejected for {instrument_id}: only available for perpetual instruments"
                );
                return Ok(());
            }

            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let interval = self.get_interval(&cmd.params);

            log::debug!(
                "Unsubscribing from funding rates for {} (perpetual channel, interval: {})",
                instrument_id,
                interval.map_or("100ms (default)".to_string(), |i| i.to_string())
            );

            self.spawn_command(async move {
                if let Err(e) = ws
                    .unsubscribe_perpetual_interest_rates_updates(instrument_id, interval)
                    .await
                {
                    log::error!(
                        "Failed to unsubscribe from funding rates for {instrument_id}: {e}"
                    );
                }
            });

            Ok(())
        })
    }

    fn unsubscribe_option_greeks(&mut self, cmd: &UnsubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = &cmd.with_instrument_ids(instrument_id);
            let ws = self
                .ws_client
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
                .clone();
            let interval = self.get_interval(&cmd.params);

            // Remove subscription tracking so handler stops emitting OptionGreeks
            self.option_greeks_subs.remove(&instrument_id);

            log::debug!(
                "Unsubscribing from option greeks for {} (via ticker channel, interval: {})",
                instrument_id,
                interval.map_or("100ms (default)".to_string(), |i| i.to_string())
            );

            self.spawn_command(async move {
                if let Err(e) = ws.unsubscribe_ticker(instrument_id, interval).await {
                    log::error!(
                        "Failed to unsubscribe from option greeks for {instrument_id}: {e}"
                    );
                }
            });

            Ok(())
        })
    }

    fn unsubscribe(&mut self, cmd: &UnsubscribeCustomData) -> anyhow::Result<()> {
        let data_type = cmd.data_type.type_name();
        if data_type != "DeribitVolatilityIndex" {
            log::warn!("Unsupported custom data unsubscription: {data_type}");
            return Ok(());
        }

        let Some(index_name) = cmd
            .data_type
            .metadata()
            .as_ref()
            .and_then(|m| m.get("index_name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
        else {
            log::warn!(
                "Rejected Deribit volatility index unsubscription: missing required metadata `index_name`"
            );
            return Ok(());
        };

        log::debug!("Unsubscribing from Deribit volatility index: {index_name}");

        let ws = self
            .ws_client
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
            .clone();

        self.spawn_command(async move {
            if let Err(e) = ws.unsubscribe_volatility_index(&index_name).await {
                log::error!("Failed to unsubscribe from volatility index {index_name}: {e}");
            }
        });

        Ok(())
    }

    fn request_instruments(&self, request: RequestInstruments) -> anyhow::Result<()> {
        let publish = request.start.is_none() && request.end.is_none();
        if !publish {
            log::warn!(
                "Requesting instruments for {:?} with time bounds, which have no effect",
                request.venue
            );
        }

        let http_client = self.http_client.clone();
        let ws_client = self.ws_client.clone();
        let instruments_cache = Arc::clone(&self.instruments);
        let instruments_lock = Arc::clone(&self.instruments_lock);
        let sender = self.data_sender.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let params = request.params;
        let clock = self.clock;
        let venue = *DERIBIT_VENUE;

        // Get product types from config, default to Future if empty
        let product_types = if self.config.product_types.is_empty() {
            vec![crate::http::models::DeribitProductType::Future]
        } else {
            self.config.product_types.clone()
        };

        let fetch = async move {
            let mut all_instruments = Vec::new();
            let mut failures = Vec::new();

            for product_type in &product_types {
                log::debug!(
                    "Requesting instruments for currency=ANY, product_type={product_type:?}"
                );

                match http_client
                    .request_instruments(DeribitCurrency::ANY, Some(*product_type))
                    .await
                {
                    Ok(instruments) => {
                        log::debug!(
                            "Fetched {} instruments for ANY/{:?}",
                            instruments.len(),
                            product_type
                        );

                        all_instruments.extend(instruments);
                    }
                    Err(e) => {
                        let failure = format!("ANY/{product_type:?}: {e:#}");
                        failures.push(failure);
                    }
                }
            }

            let failure = (!failures.is_empty()).then(|| {
                let failures = failures.join("; ");
                format!("failed to request Deribit instruments: {failures}")
            });

            if let Some(reason) = &failure
                && all_instruments.is_empty()
            {
                anyhow::bail!("{reason}");
            }

            Ok((http_client, all_instruments, failure))
        };

        let respond =
            move |(http_client, mut all_instruments, failure): (_, Vec<InstrumentAny>, _)| {
                let current = cache_fetched_instruments(
                    &mut all_instruments,
                    &instruments_cache,
                    &http_client,
                    ws_client.as_ref(),
                    publish,
                );

                if publish {
                    publish_instruments(current, &sender);
                }

                let response = InstrumentsResponse::new(
                    request_id,
                    client_id,
                    venue,
                    all_instruments,
                    start_nanos,
                    end_nanos,
                    clock.get_time_ns(),
                    params,
                );

                let response = DataResponse::Instruments(response);
                match failure {
                    Some(reason) => Err(PartialResponse { reason, response }.into()),
                    None => Ok(response),
                }
            };

        self.spawn_request_with_response(
            "instruments request",
            request_id,
            fetch,
            Some(instruments_lock),
            respond,
        )
    }

    fn request_instrument(&self, request: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        if request.start.is_some() {
            log::warn!(
                "Requesting instrument {instrument_id} with specified `start` which has no effect"
            );
        }

        if request.end.is_some() {
            log::warn!(
                "Requesting instrument {instrument_id} with specified `end` which has no effect"
            );
        }

        log::debug!("Fetching instrument {instrument_id} from API");

        let http_client = self.http_client.clone();
        let ws_client = self.ws_client.clone();
        let instruments_cache = Arc::clone(&self.instruments);
        let instruments_lock = Arc::clone(&self.instruments_lock);
        let sender = self.data_sender.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let publish = request.start.is_none() && request.end.is_none();
        let params = request.params;
        let clock = self.clock;

        let fetch = async move {
            let instrument = http_client
                .request_instrument(instrument_id)
                .await
                .with_context(|| format!("failed to request Deribit instrument {instrument_id}"))?;
            log::debug!("Successfully fetched instrument: {instrument_id}");

            Ok((http_client, instrument))
        };

        let respond = move |(http_client, mut instrument)| {
            let current = cache_fetched_instruments(
                std::slice::from_mut(&mut instrument),
                &instruments_cache,
                &http_client,
                ws_client.as_ref(),
                publish,
            );

            if publish {
                publish_instruments(current, &sender);
            }

            let response = InstrumentResponse::new(
                request_id,
                client_id,
                instrument.id(),
                instrument,
                start_nanos,
                end_nanos,
                clock.get_time_ns(),
                params,
            );

            Ok(DataResponse::Instrument(Box::new(response)))
        };

        self.spawn_request_with_response(
            "instrument request",
            request_id,
            fetch,
            Some(instruments_lock),
            respond,
        )
    }

    fn request_trades(&self, request: RequestTrades) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;
        self.validate_public_trades(instrument_id)?;

        let http_client = self.http_client.clone();
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        self.spawn_request_task(
            "trade request",
            request_id,
            move |cancelled| async move {
                let mut trades = Vec::new();
                let result = tokio::select! {
                    biased;
                    () = cancelled.cancelled() => Err(anyhow::anyhow!("Deribit trade request cancelled")),
                    result = http_client.collect_trades(instrument_id, start, end, limit, &mut trades) => {
                        result.with_context(|| format!("failed to request Deribit trades for {instrument_id}"))
                    }
                };

                let has_trades = !trades.is_empty();

                let respond = || {
                    DataResponse::Trades(TradesResponse::new(
                        request_id,
                        client_id,
                        instrument_id,
                        trades,
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    ))
                };

                match result {
                    Ok(()) => Ok(respond()),
                    Err(e) if has_trades => Err(PartialResponse {
                        reason: format!("{e:#}"),
                        response: respond(),
                    }
                    .into()),
                    Err(e) => Err(e),
                }
            },
            None,
            Ok,
        )
    }

    fn request_funding_rates(&self, request: RequestFundingRates) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;
        let http_client = self.http_client.clone();
        let start = request.start;
        let end = request.end;
        let limit = request.limit;
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;

        self.spawn_request_task(
            "funding rates request",
            request_id,
            move |cancelled| async move {
                let (rates, result) = http_client
                    .request_funding_rates(instrument_id, start, end, limit, &cancelled)
                    .await;

                let result = result.with_context(|| {
                    format!("failed to request Deribit funding rates for {instrument_id}")
                });

                let has_rates = !rates.is_empty();
                let response = DataResponse::FundingRates(FundingRatesResponse::new(
                    request_id,
                    client_id,
                    instrument_id,
                    rates,
                    datetime_to_unix_nanos(start),
                    datetime_to_unix_nanos(end),
                    clock.get_time_ns(),
                    params,
                ));

                match result {
                    Ok(()) => Ok(response),
                    Err(e) if has_rates => Err(PartialResponse {
                        reason: format!("{e:#}"),
                        response,
                    }
                    .into()),
                    Err(e) => Err(e),
                }
            },
            None,
            Ok,
        )
    }

    fn request_bars(&self, request: RequestBars) -> anyhow::Result<()> {
        let bar_type = request.single_bar_type()?;
        ensure_supported_bar_price_type(bar_type)?;
        self.validate_public_trades(bar_type.instrument_id())?;

        let http_client = self.http_client.clone();
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        self.spawn_request("bar request", request_id, async move {
            let bars = http_client
                .request_bars(bar_type, start, end, limit)
                .await
                .with_context(|| format!("failed to request Deribit bars for {bar_type}"))?;

            let response = BarsResponse::new(
                request_id,
                client_id,
                bar_type,
                bars,
                start_nanos,
                end_nanos,
                clock.get_time_ns(),
                params,
            );

            Ok(DataResponse::Bars(response))
        })
    }

    fn request_book_snapshot(&self, request: RequestBookSnapshot) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http_client = self.http_client.clone();
        let depth = request.depth.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;

        self.spawn_request("book snapshot request", request_id, async move {
            let book = http_client
                .request_book_snapshot(instrument_id, depth)
                .await
                .with_context(|| {
                    format!("failed to request Deribit book snapshot for {instrument_id}")
                })?;

            let response = BookResponse::new(
                request_id,
                client_id,
                instrument_id,
                book,
                None,
                None,
                clock.get_time_ns(),
                params,
            );

            Ok(DataResponse::Book(response))
        })
    }

    fn request_data(&self, request: RequestCustomData) -> anyhow::Result<()> {
        if request.data_type.type_name() != Self::BOOK_SUMMARY_TYPE_NAME {
            anyhow::bail!(
                "Unsupported Deribit custom data request: {}",
                request.data_type.type_name()
            );
        }

        let currency = Self::book_summary_metadata_currency(&request.data_type)?;
        let kind = Self::book_summary_metadata_kind(&request.data_type);
        let kind_str = kind.as_deref().unwrap_or("option").to_string();
        let data_type = Self::book_summary_data_type(&currency, &kind_str);
        let http_client = self.http_client.clone();
        let request_id = request.request_id;
        let client_id = request.client_id;
        let params = request.params;
        let clock = self.clock;
        let venue = *DERIBIT_VENUE;
        let start = request.start;
        let end = request.end;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        self.spawn_request("book summary request", request_id, async move {
            log::debug!(
                "Requesting Deribit book summaries for currency={currency} kind={kind_str}"
            );

            let summaries = http_client
                .request_book_summaries_kind(&currency, Some(&kind_str))
                .await
                .with_context(|| {
                    format!("failed to request Deribit book summaries for {currency}/{kind_str}")
                })?;

            let ts = clock.get_time_ns();

            let data: Vec<CustomData> = summaries
                .into_iter()
                .map(|raw| {
                    CustomData::new(
                        Arc::new(DeribitBookSummary::from_raw(raw, ts)),
                        data_type.clone(),
                    )
                })
                .collect();

            let response = CustomDataResponse::new(
                request_id,
                client_id,
                Some(venue),
                data_type,
                data,
                start_nanos,
                end_nanos,
                ts,
                params,
            );

            Ok(DataResponse::Data(response))
        })
    }

    fn request_option_chain_reference_price(
        &self,
        request: RequestOptionChainReferencePrice,
    ) -> anyhow::Result<()> {
        let series_id = request.series_id;
        let instrument_id = request.instrument_id;
        let http_client = self.http_client.clone();
        let sender = self.data_sender.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id());
        let params = request.params;
        let clock = self.clock;

        self.spawn_command(async move {
            let instrument_name = instrument_id.symbol.to_string();
            let price = match http_client.request_ticker(&instrument_name).await {
                Ok(ticker) => ticker.underlying_price.and_then(|decimal| {
                    if decimal <= Decimal::ZERO {
                        return None;
                    }

                    match Price::from_decimal(decimal) {
                        Ok(price) => Some(price),
                        Err(e) => {
                            log::warn!(
                                "Invalid Deribit option-chain reference price for {instrument_id}: {e}"
                            );
                            None
                        }
                    }
                }),
                Err(e) => {
                    log::error!(
                        "Option-chain reference price request failed for {series_id}: {e:?}"
                    );
                    None
                }
            };

            let response = DataResponse::OptionChainReferencePrice(
                OptionChainReferencePriceResponse::new(
                    request_id,
                    client_id,
                    series_id,
                    price,
                    clock.get_time_ns(),
                    params,
                ),
            );

            if let Err(e) = sender.send(DataEvent::Response(response)) {
                log::error!("Failed to send option-chain reference price response: {e}");
            }
        });

        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
struct PartialResponse {
    reason: String,
    response: DataResponse,
}

struct RequestCompletion {
    request_id: UUID4,
    description: &'static str,
    sender: EventSender<DataEvent>,
    admitted: AtomicBool,
    completed: AtomicBool,
}

impl RequestCompletion {
    fn complete(&self, result: anyhow::Result<DataResponse>) {
        self.completed.store(true, Ordering::Relaxed);

        let event = match result {
            Ok(response) => DataEvent::Response(response),
            Err(e) => {
                let reason = format!("{e:#}");
                let response = e
                    .downcast::<PartialResponse>()
                    .ok()
                    .map(|partial| partial.response);
                DataEvent::RequestFailed(DataRequestFailed {
                    request_id: self.request_id,
                    reason,
                    response,
                })
            }
        };

        if let Err(e) = self.sender.send(event) {
            log::error!(
                "Failed to complete Deribit {} {}: {e}",
                self.description,
                self.request_id
            );
        }
    }
}

impl Drop for RequestCompletion {
    fn drop(&mut self) {
        if *self.admitted.get_mut() && !*self.completed.get_mut() {
            self.complete(Err(anyhow::anyhow!(
                "Deribit {} dropped before completion",
                self.description
            )));
        }
    }
}

impl DeribitDataClient {
    fn subscribe_trades_member(
        &self,
        instrument_id: InstrumentId,
        cmd: &SubscribeTrades,
    ) -> anyhow::Result<()> {
        self.validate_public_trades(instrument_id)?;
        let command_id = cmd.command_id;
        let needs_load = self.prepare_subscribe(instrument_id)?;
        let subscribe_combo_legs = Self::subscribe_combo_legs(&cmd.params);

        let ws = self
            .ws_client
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("WebSocket client not initialized"))?
            .clone();
        let http_client = self.http_client.clone();
        let instruments = Arc::clone(&self.instruments);
        let instruments_lock = Arc::clone(&self.instruments_lock);
        let cancellation = self.command_tasks.cancellation_token();
        let sender = self.data_sender.clone();
        let combo_leg_trade_subs = Arc::clone(&self.combo_leg_trade_subs);
        let auto_load_missing_instruments = self.config.auto_load_missing_instruments;
        let interval = self.get_interval(&cmd.params);

        log::debug!(
            "Subscribing to trades for {} (interval: {})",
            instrument_id,
            interval.map_or("100ms (default)".to_string(), |i| i.to_string())
        );

        self.spawn_command(async move {
            if needs_load
                && let Err(e) =
                    Self::lazy_load_instrument(&http_client, &ws, &instruments, instrument_id, &instruments_lock, &cancellation, &sender).await
            {
                log::error!("Lazy-load failed for {instrument_id} (trades): {e}");
                return;
            }

            let mut subscription_ids = vec![instrument_id];
            if subscribe_combo_legs {
                subscription_ids.extend(Self::load_combo_trade_legs(
                    &http_client, &ws, &instruments, instrument_id, auto_load_missing_instruments,
                    &instruments_lock, (&cancellation, &sender),
                ).await);
            }

            let subscription_count = subscription_ids.len();
            let mut opened_leg_ids = Vec::new();

            for subscription_id in subscription_ids {
                if let Err(e) = ws.subscribe_trades(subscription_id, interval).await {
                    log::error!("Failed to subscribe to trades for {subscription_id}: {e}");
                    continue;
                }

                if subscription_id != instrument_id {
                    opened_leg_ids.push(subscription_id);
                }
            }

            Self::track_combo_leg_trade_subs(
                &combo_leg_trade_subs,
                instrument_id,
                &opened_leg_ids,
            );

            log::debug!(
                "Processed trade subscription batch: command_id={command_id}, requests={subscription_count}, instrument={instrument_id}"
            );
        });

        Ok(())
    }

    async fn load_combo_trade_legs(
        http_client: &DeribitHttpClient,
        ws_client: &DeribitWebSocketClient,
        instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
        instrument_id: InstrumentId,
        auto_load_missing_instruments: bool,
        instruments_lock: &Mutex<()>,
        publication: (&CancellationToken, &EventSender<DataEvent>),
    ) -> Vec<InstrumentId> {
        let mut subscription_ids = Vec::new();
        let leg_ids = Self::combo_leg_trade_ids(instruments, instrument_id);
        if leg_ids.is_empty() {
            log::warn!(
                "No Deribit combo legs found for trade subscription opt-in on {instrument_id}"
            );
        }

        for leg_id in leg_ids {
            if !instruments.contains_key(&leg_id) {
                if !auto_load_missing_instruments {
                    log::error!(
                        "Instrument {leg_id} not found and `auto_load_missing_instruments` is disabled"
                    );
                    continue;
                }

                if let Err(e) = Self::lazy_load_instrument(
                    http_client,
                    ws_client,
                    instruments,
                    leg_id,
                    instruments_lock,
                    publication.0,
                    publication.1,
                )
                .await
                {
                    log::error!("Lazy-load failed for {leg_id} (combo leg trades): {e}");
                    continue;
                }
            }

            subscription_ids.push(leg_id);
        }

        subscription_ids
    }
}

#[derive(Debug)]
struct BookDeltasSubscription {
    channel: Arc<str>,
    owners: IndexMap<BookDeltasParams, BookDeltasOwners>,
    state: BookDeltasSubscriptionState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BookDeltasSubscriptionState {
    Pending,
    Acquired,
    Failed,
}

#[derive(Debug, Default)]
struct BookDeltasOwners {
    acquisitions: AHashSet<UUID4>,
    references: usize,
}

impl BookDeltasOwners {
    fn retain(&mut self, command_id: UUID4) {
        if self.acquisitions.insert(command_id) {
            self.references += 1;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BookDeltasParams {
    group: Option<Value>,
    depth: Option<Value>,
    interval: Option<DeribitUpdateInterval>,
}

impl BookDeltasParams {
    fn parse(params: Option<&Params>) -> anyhow::Result<Self> {
        let interval = params
            .and_then(|params| params.get("interval"))
            .map(|interval| {
                let interval = interval
                    .as_str()
                    .context("book interval must be a string")?;
                interval
                    .parse()
                    .with_context(|| format!("invalid Deribit book interval {interval:?}"))
            })
            .transpose()?;

        // Keep the supplied selectors even when the channel uses defaults or ignores them
        let group = params.and_then(|params| params.get("group")).cloned();
        let depth = params.and_then(|params| params.get("depth")).cloned();

        Ok(Self {
            group,
            depth,
            interval,
        })
    }
}

fn book_deltas_depth(
    cmd: &SubscribeBookDeltas,
    params_depth: Option<&Value>,
) -> anyhow::Result<u32> {
    let depth = if let Some(depth) = cmd.depth {
        u32::try_from(depth.get())
    } else if let Some(depth) = params_depth.and_then(Value::as_u64) {
        u32::try_from(depth)
    } else {
        Ok(DERIBIT_BOOK_DEFAULT_DEPTH)
    }
    .context("Deribit book depth exceeds the supported integer range")?;

    anyhow::ensure!(
        DERIBIT_BOOK_VALID_DEPTHS.contains(&depth),
        "invalid depth {depth}, supported depths are {DERIBIT_BOOK_VALID_DEPTHS:?}"
    );
    Ok(depth)
}

// Caches and publishes refreshed instruments unless shutdown has begun, taking the lock orders
// a refresh against `stop` and `reset`, so one finishing during either cannot repopulate the
// cache or publish after it.
fn cache_instruments(
    mut fetched: Vec<InstrumentAny>,
    instruments: &AtomicMap<InstrumentId, InstrumentAny>,
    http_client: &DeribitHttpClient,
    ws_client: Option<&DeribitWebSocketClient>,
    sender: &EventSender<DataEvent>,
    cancellation: &CancellationToken,
    instruments_lock: &Mutex<()>,
) {
    fetched.sort_by_key(|instrument| instrument.id());
    let _guard = instruments_lock.lock();

    if cancellation.is_cancelled() {
        return;
    }

    let previous = instruments.load();
    let mut current =
        cache_fetched_instruments(&mut fetched, instruments, http_client, ws_client, true);
    current.retain(|instrument| {
        previous
            .get(&instrument.id())
            .is_none_or(|cached| !cached.same_definition(instrument))
    });

    publish_instruments(current, sender);
}

fn publish_instruments(instruments: Vec<InstrumentAny>, sender: &EventSender<DataEvent>) {
    for instrument in instruments {
        if let Err(e) = sender.send(DataEvent::Data(instrument.into())) {
            log::warn!("Failed to send instrument: {e}");
        }
    }
}

fn cache_fetched_instruments(
    fetched: &mut [InstrumentAny],
    instruments: &AtomicMap<InstrumentId, InstrumentAny>,
    http_client: &DeribitHttpClient,
    ws_client: Option<&DeribitWebSocketClient>,
    apply: bool,
) -> Vec<InstrumentAny> {
    let cached = instruments.load();
    let current: Vec<_> = fetched
        .iter_mut()
        .filter_map(|instrument| {
            if let Some(cached) = cached.get(&instrument.id()) {
                if cached.ts_init() > instrument.ts_init() {
                    return None;
                }

                preserve_combo_leg_info(instrument, cached);
            }

            Some(instrument.clone())
        })
        .collect();

    drop(cached);

    if !apply || current.is_empty() {
        return current;
    }

    instruments.rcu(|map| {
        for instrument in &current {
            map.insert(instrument.id(), instrument.clone());
        }
    });

    http_client.cache_instruments(&current);
    if let Some(ws) = ws_client {
        ws.cache_instruments(&current);
    }

    current
}

// `request_instruments` still succeeds when its supplementary `get_combos` request fails, returning
// combos without leg metadata, so carry the last known legs forward until a later refresh reloads
// them and combo leg subscriptions keep working.
fn preserve_combo_leg_info(instrument: &mut InstrumentAny, cached: &InstrumentAny) {
    let (info, cached_info) = match (instrument, cached) {
        (InstrumentAny::CryptoOptionSpread(spread), InstrumentAny::CryptoOptionSpread(cached)) => {
            (&mut spread.info, &cached.info)
        }
        (
            InstrumentAny::CryptoFuturesSpread(spread),
            InstrumentAny::CryptoFuturesSpread(cached),
        ) => (&mut spread.info, &cached.info),
        _ => return,
    };

    if info
        .as_ref()
        .is_some_and(|info| info.contains_key("deribit_combo_legs"))
    {
        return;
    }

    let Some(cached_info) = cached_info
        .as_ref()
        .filter(|cached_info| cached_info.contains_key("deribit_combo_legs"))
    else {
        return;
    };

    let mut merged = info.as_ref().map_or_default(|info| IndexMap::clone(info));

    for key in [
        "deribit_combo_id",
        "deribit_combo_state",
        "deribit_combo_legs",
    ] {
        if let Some(value) = cached_info.get(key) {
            merged.insert(key.to_string(), value.clone());
        }
    }

    *info = Some(Params::new(merged));
}

#[cfg(test)]
#[path = "../tests/integration/data_client.rs"]
mod data_client_tests;

#[cfg(test)]
mod tests {
    use nautilus_common::live::runner::replace_data_event_sender;
    use nautilus_core::UnixNanos;
    use rstest::rstest;

    use super::*;
    use crate::{
        common::{
            consts::DERIBIT_CLIENT_ID, parse::parse_deribit_instrument_any,
            rpc::DeribitJsonRpcResponse, testing::load_test_json,
        },
        http::models::DeribitInstrument,
    };

    fn perpetual(ts_init: u64) -> InstrumentAny {
        let response: DeribitJsonRpcResponse<Vec<DeribitInstrument>> =
            serde_json::from_str(&load_test_json("http_get_instruments.json")).unwrap();
        let definition = response
            .result
            .unwrap()
            .into_iter()
            .find(|instrument| instrument.instrument_name == "BTC-PERPETUAL")
            .unwrap();
        let ts_init = UnixNanos::from(ts_init);
        parse_deribit_instrument_any(&definition, ts_init, ts_init)
            .unwrap()
            .unwrap()
    }

    #[rstest]
    #[tokio::test]
    async fn test_instrument_refresh_caches_new_timestamp_without_republishing() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let client =
            DeribitDataClient::new(*DERIBIT_CLIENT_ID, DeribitDataClientConfig::default()).unwrap();
        let id = perpetual(1).id();
        client.instruments.insert(id, perpetual(1));

        cache_instruments(
            vec![perpetual(2)],
            &client.instruments,
            &client.http_client,
            client.ws_client.as_ref(),
            &client.data_sender,
            &client.cancellation_token,
            &client.instruments_lock,
        );

        assert_eq!(
            client.instruments.get_cloned(&id).unwrap().ts_init(),
            UnixNanos::from(2)
        );
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    #[case::stop("stop")]
    #[case::reset("reset")]
    #[case::dispose("dispose")]
    #[tokio::test]
    async fn test_cache_instruments_rejects_completion_after_shutdown(#[case] shutdown: &str) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let mut client =
            DeribitDataClient::new(*DERIBIT_CLIENT_ID, DeribitDataClientConfig::default()).unwrap();
        let original = perpetual(1);
        let instrument_id = original.id();
        client.instruments.insert(instrument_id, original);
        let cancellation = client.cancellation_token.clone();
        match shutdown {
            "stop" => client.stop().unwrap(),
            "reset" => client.reset().unwrap(),
            "dispose" => client.dispose().unwrap(),
            _ => unreachable!(),
        }

        cache_instruments(
            vec![perpetual(2)],
            &client.instruments,
            &client.http_client,
            client.ws_client.as_ref(),
            &client.data_sender,
            &cancellation,
            &client.instruments_lock,
        );

        let expected = (shutdown != "reset").then_some(UnixNanos::from(1));
        assert_eq!(
            client
                .instruments
                .get_cloned(&instrument_id)
                .map(|instrument| instrument.ts_init()),
            expected
        );
        assert!(
            client
                .http_client
                .get_instrument(&instrument_id.symbol.inner())
                .is_none()
        );
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn test_cache_instruments_drops_older_refresh() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let client =
            DeribitDataClient::new(*DERIBIT_CLIENT_ID, DeribitDataClientConfig::default()).unwrap();
        let latest = perpetual(20);
        let id = latest.id();
        cache_fetched_instruments(
            &mut [latest],
            &client.instruments,
            &client.http_client,
            client.ws_client.as_ref(),
            true,
        );

        cache_instruments(
            vec![perpetual(10)],
            &client.instruments,
            &client.http_client,
            client.ws_client.as_ref(),
            &client.data_sender,
            &client.cancellation_token,
            &client.instruments_lock,
        );

        assert_eq!(
            client.instruments.get_cloned(&id).unwrap().ts_init(),
            UnixNanos::from(20)
        );
        assert_eq!(
            client
                .http_client
                .get_instrument(&id.symbol.inner())
                .unwrap()
                .ts_init(),
            UnixNanos::from(20),
        );
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
    }

    fn combo(fixture: &str, legs: Option<&str>) -> InstrumentAny {
        let response: DeribitJsonRpcResponse<Vec<DeribitInstrument>> =
            serde_json::from_str(&load_test_json(fixture)).unwrap();
        let definition = response.result.unwrap().remove(0);
        let ts_init = UnixNanos::default();
        let mut instrument = parse_deribit_instrument_any(&definition, ts_init, ts_init)
            .unwrap()
            .unwrap();

        let info = legs.map(|leg| {
            Params::new(IndexMap::from([(
                "deribit_combo_legs".to_string(),
                serde_json::json!([{ "instrument_name": leg }]),
            )]))
        });

        match &mut instrument {
            InstrumentAny::CryptoOptionSpread(spread) => spread.info = info,
            InstrumentAny::CryptoFuturesSpread(spread) => spread.info = info,
            _ => panic!("expected spread, was {instrument:?}"),
        }

        instrument
    }

    fn combo_leg_name(instrument: &InstrumentAny) -> Option<&str> {
        let info = match instrument {
            InstrumentAny::CryptoOptionSpread(spread) => spread.info.as_ref(),
            InstrumentAny::CryptoFuturesSpread(spread) => spread.info.as_ref(),
            _ => None,
        }?;

        info.get("deribit_combo_legs")?[0]["instrument_name"].as_str()
    }

    #[rstest]
    #[case::option_preserved(
        "http_get_instruments_option_combo.json",
        None,
        Some("cached"),
        Some("cached")
    )]
    #[case::futures_preserved(
        "http_get_instruments_future_combo.json",
        None,
        Some("cached"),
        Some("cached")
    )]
    #[case::fresh_wins(
        "http_get_instruments_future_combo.json",
        Some("fresh"),
        Some("cached"),
        Some("fresh")
    )]
    #[case::nothing_cached("http_get_instruments_future_combo.json", None, None, None)]
    #[tokio::test]
    async fn test_cache_fetched_instruments_preserves_response_combo_legs(
        #[case] fixture: &str,
        #[case] fetched_legs: Option<&str>,
        #[case] cached_legs: Option<&str>,
        #[case] expected: Option<&str>,
        #[values(true, false)] apply: bool,
    ) {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let client =
            DeribitDataClient::new(*DERIBIT_CLIENT_ID, DeribitDataClientConfig::default()).unwrap();
        let mut fetched = [combo(fixture, fetched_legs)];
        let cached = combo(fixture, cached_legs);
        let id = cached.id();
        client.instruments.insert(id, cached);

        let accepted = cache_fetched_instruments(
            &mut fetched,
            &client.instruments,
            &client.http_client,
            client.ws_client.as_ref(),
            apply,
        );

        assert_eq!(combo_leg_name(&fetched[0]), expected);
        assert_eq!(combo_leg_name(&accepted[0]), expected);
        let stored = client.instruments.get_cloned(&id).unwrap();
        assert_eq!(
            combo_leg_name(&stored),
            if apply { expected } else { cached_legs }
        );
    }
}
