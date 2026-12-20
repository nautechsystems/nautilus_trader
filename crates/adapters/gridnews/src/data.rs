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

//! Historical requests and live subscriptions routed by client ID.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use nautilus_common::{
    clients::DataClient,
    live::sender::EventSender,
    messages::{
        DataEvent,
        data::{
            CustomDataResponse, DataRequestFailed, DataResponse, RequestCustomData,
            SubscribeCustomData, UnsubscribeCustomData,
        },
    },
};
use nautilus_core::{
    Params, UUID4, datetime::try_datetime_to_unix_nanos, string::secret::SecretString,
};
use nautilus_live::task::TaskGroup;
use nautilus_model::{
    data::{CustomDataTrait, DataType},
    identifiers::{ClientId, Venue},
};
use nautilus_network::websocket::WebSocketConfig;
use parking_lot::Mutex;

use crate::{
    config::{GridNewsDataClientConfig, resolve_api_key},
    http::{GridNewsHttpClient, SearchQuery},
    news::GridNewsEvent,
    stream::{self, FilterIntent},
};

const TASK_GRACE: Duration = Duration::from_secs(1);
const CLIENT_DISCONNECTED: &str = "GridNews client is disconnected";

/// A data client for historical and live
/// [GridNews](https://www.gridnews.io/docs/introduction?ref=nautilus) data.
pub struct GridNewsDataClient {
    client_id: ClientId,
    api_key: SecretString,
    http_client: Arc<GridNewsHttpClient>,
    stream_config: WebSocketConfig,
    sender: EventSender<DataEvent>,
    session_tasks: TaskGroup,
    command_tasks: TaskGroup,
    pending: Arc<Mutex<Vec<UUID4>>>,
    desired: Option<tokio::sync::watch::Sender<FilterIntent>>,
    session_established: bool,
}

impl GridNewsDataClient {
    /// Creates a data client without sending a request.
    ///
    /// The first subscription opens a connection to the Stream API.
    ///
    /// # Errors
    ///
    /// Returns an error if the API key, either URL, or the request rate is invalid, or the transport
    /// cannot be created.
    pub fn new(
        client_id: ClientId,
        config: &GridNewsDataClientConfig,
        sender: EventSender<DataEvent>,
    ) -> anyhow::Result<Self> {
        let api_key = resolve_api_key(config.api_key.clone())?;
        let http_client =
            GridNewsHttpClient::new(&api_key, config.http_url(), config.max_requests_per_second)?;
        let stream_config = stream::configuration(config.ws_url())?;

        Ok(Self {
            client_id,
            api_key,
            http_client: Arc::new(http_client),
            stream_config,
            sender,
            session_tasks: TaskGroup::new(),
            command_tasks: TaskGroup::new(),
            pending: Arc::default(),
            desired: None,
            session_established: false,
        })
    }

    fn check_subscription(
        &self,
        client_id: Option<ClientId>,
        data_type: &DataType,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(self.session_established, CLIENT_DISCONNECTED);
        anyhow::ensure!(
            client_id == Some(self.client_id),
            "Invalid GridNews subscription client ID"
        );
        anyhow::ensure!(
            data_type.type_name() == GridNewsEvent::type_name_static()
                && data_type.metadata().is_none()
                && data_type.identifier().is_none(),
            "GridNews subscriptions require the GridNewsEvent data type without metadata or identifier",
        );
        Ok(())
    }
}

impl Drop for GridNewsDataClient {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[async_trait(?Send)]
impl DataClient for GridNewsDataClient {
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

        if let Some(desired) = self.desired.take() {
            desired.send_modify(|intent| intent.set(None));
        }

        self.session_tasks.abort();
        let mut pending = self.pending.lock();
        self.command_tasks.abort();

        for request_id in pending.drain(..) {
            let event = request_failed(request_id, "GridNews client disconnected".into());
            send_result(&self.sender, event);
        }

        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.stop()
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        self.stop()
    }

    fn is_connected(&self) -> bool {
        self.session_established
    }

    fn is_disconnected(&self) -> bool {
        !self.session_established
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        for tasks in [&self.session_tasks, &self.command_tasks] {
            if !tasks.is_open() {
                tasks.finish_shutdown(Duration::ZERO, TASK_GRACE).await?;
                tasks.start_generation()?;
            }
        }

        self.session_established = true;
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.stop()?;
        let (session, command) = tokio::join!(
            self.session_tasks
                .finish_shutdown(Duration::ZERO, TASK_GRACE),
            self.command_tasks
                .finish_shutdown(Duration::ZERO, TASK_GRACE),
        );
        session?;
        command?;
        Ok(())
    }

    fn subscribe(&mut self, cmd: SubscribeCustomData) -> anyhow::Result<()> {
        self.check_subscription(cmd.client_id, &cmd.data_type)?;
        let symbol = cmd
            .params
            .as_ref()
            .and_then(|params| params.get_str("symbol"));

        let symbol = symbol.map(str::trim).filter(|symbol| {
            !symbol.is_empty() && !symbol.contains(',') && !symbol.chars().any(char::is_whitespace)
        });

        let symbol =
            symbol.ok_or_else(|| anyhow::anyhow!("GridNews requires one nonempty symbol"))?;
        let symbol = symbol.to_ascii_uppercase();

        if let Some(desired) = &self.desired {
            anyhow::ensure!(
                !desired.is_closed(),
                "GridNews stream stopped, reconnect the client"
            );
            desired.send_modify(|intent| intent.set(Some(symbol)));
        } else {
            let mut intent = FilterIntent::default();
            intent.set(Some(symbol));
            let (desired, receiver) = tokio::sync::watch::channel(intent);
            let config = self.stream_config.clone();
            let api_key = self.api_key.clone();
            let sender = self.sender.clone();
            let http = Arc::clone(&self.http_client);

            self.session_tasks
                .spawn(stream::run(config, api_key, receiver, sender, http))?;
            self.desired = Some(desired);
        }

        Ok(())
    }

    fn unsubscribe(&mut self, cmd: &UnsubscribeCustomData) -> anyhow::Result<()> {
        self.check_subscription(cmd.client_id, &cmd.data_type)?;

        if let Some(desired) = &self.desired {
            desired.send_modify(|intent| intent.set(None));
        }

        Ok(())
    }

    fn request_data(&self, request: RequestCustomData) -> anyhow::Result<()> {
        anyhow::ensure!(self.session_established, CLIENT_DISCONNECTED);
        anyhow::ensure!(
            request.client_id == self.client_id,
            "Invalid GridNews request client ID",
        );
        anyhow::ensure!(
            request.data_type.type_name() == GridNewsEvent::type_name_static(),
            "Invalid GridNews request data type",
        );
        let query = search_query(&request)?;
        let start = try_datetime_to_unix_nanos(query.from)?;
        let end = try_datetime_to_unix_nanos(query.to)?;

        let request_id = request.request_id;
        let http_client = Arc::clone(&self.http_client);
        let sender = self.sender.clone();
        let pending = Arc::clone(&self.pending);
        let mut state = self.pending.lock();
        anyhow::ensure!(
            !state.contains(&request_id),
            "Duplicate GridNews request ID"
        );

        self.command_tasks.spawn(async move {
            let result = Box::pin(http_client.search(query)).await;
            let mut state = pending.lock();

            let Some(index) = state.iter().position(|id| *id == request_id) else {
                return;
            };

            state.remove(index);

            let event = match result {
                Ok(result) => {
                    let response = CustomDataResponse::new(
                        request_id,
                        request.client_id,
                        None,
                        request.data_type,
                        result.events,
                        Some(start),
                        Some(end),
                        result.observed_at,
                        request.params,
                    );

                    DataEvent::Response(DataResponse::Data(response))
                }
                Err(e) => request_failed(request_id, e.to_string()),
            };

            send_result(&sender, event);
        })?;

        state.push(request_id);

        Ok(())
    }
}

fn search_query(request: &RequestCustomData) -> anyhow::Result<SearchQuery> {
    let from = request
        .start
        .ok_or_else(|| anyhow::anyhow!("GridNews search requires a start bound"))?;
    let to = request
        .end
        .ok_or_else(|| anyhow::anyhow!("GridNews search requires an end bound"))?;
    anyhow::ensure!(from <= to, "GridNews search start exceeds end");
    let limit = request
        .limit
        .ok_or_else(|| anyhow::anyhow!("GridNews search requires a nonzero result limit"))?;
    let params = request.params.as_ref();
    anyhow::ensure!(
        params.is_none_or(|params| !params.contains_key("symbol")),
        "GridNews search parameter 'symbol' is unsupported, use 'symbols'",
    );
    let keyword = search_filter(params, "keyword")?;
    let symbols = search_filter(params, "symbols")?;

    Ok(SearchQuery {
        keyword,
        symbols,
        from,
        to,
        limit,
        page: 1,
    })
}

fn search_filter(params: Option<&Params>, key: &str) -> anyhow::Result<Option<String>> {
    let Some(value) = params.and_then(|params| params.get(key)) else {
        return Ok(None);
    };

    let Some(value) = value.as_str().filter(|value| !value.trim().is_empty()) else {
        anyhow::bail!("GridNews search parameter '{key}' must be a nonempty string");
    };

    Ok(Some(value.to_owned()))
}

fn request_failed(request_id: UUID4, reason: String) -> DataEvent {
    DataEvent::RequestFailed(DataRequestFailed {
        request_id,
        reason,
        response: None,
    })
}

fn send_result(sender: &EventSender<DataEvent>, event: DataEvent) {
    if let Err(e) = sender.send(event) {
        log::error!("Failed to send GridNews request result: {e}");
    }
}
