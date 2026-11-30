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

use std::{
    env::VarError,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use alloy::primitives::Address;
use anyhow::Context;
use futures_util::{Stream, StreamExt};
use nautilus_common::config::{ConfigError, check_non_empty_field};
use nautilus_core::hex;
use nautilus_live::task::{TaskJoinOutcome, TaskSlot, finish_task};
use nautilus_model::{
    defi::{Block, Blockchain, DexType, SharedChain},
    identifiers::InstrumentId,
};
use uuid::Uuid;

use super::{
    HypersyncLog,
    transform::transform_hypersync_block,
    wire::{Batch, FieldSelection, JsonClient, Query, RequestError},
};
use crate::{
    exchanges::{extended::DexExtended, get_dex_extended},
    rpc::{http::validate_execution_endpoint, types::BlockchainMessage},
};

const API_TOKEN_ENV: &str = "ENVIO_API_TOKEN";
const API_TOKEN_FORMAT: &str = "a UUID";

/// An item yielded by the contract-events stream.
///
/// Blocks are surfaced ahead of the logs from the same response so callers can populate their
/// block-timestamp cache before converting events from those blocks.
#[derive(Debug)]
pub enum PoolEventStreamItem {
    /// A block referenced by subsequent logs.
    Block(Block),
    /// A contract event log.
    Log(HypersyncLog),
}

/// The interval in milliseconds at which to check for new blocks when waiting
/// for the hypersync to index the block.
const BLOCK_POLLING_INTERVAL_MS: u64 = 50;

/// Timeout in seconds for graceful task shutdown during disconnect.
/// If the task doesn't finish within this time, it will be forcefully aborted.
const DISCONNECT_TIMEOUT_SECS: u64 = 5;

/// Minimum delay before restarting a DEX event stream or retrying a failed height request.
const DEX_EVENT_STREAM_RETRY_DELAY_MS: u64 = 1_000;

/// A client for interacting with a HyperSync API to retrieve blockchain data.
#[derive(Debug)]
pub struct HyperSyncClient {
    /// The target blockchain identifier (e.g. Ethereum, Arbitrum).
    chain: SharedChain,
    /// HTTP transport for JSON queries and archive height.
    client: Arc<JsonClient>,
    /// Background task handle for the block subscription task.
    blocks_task: TaskSlot<()>,
    /// Cancellation token for the blocks subscription task.
    blocks_cancellation_token: Option<tokio_util::sync::CancellationToken>,
    /// Background DEX event stream tasks keyed by DEX type.
    dex_event_tasks: AHashMap<DexType, DexEventStreamTask>,
    /// Channel for sending blockchain messages to the adapter data client.
    tx: Option<tokio::sync::mpsc::UnboundedSender<BlockchainMessage>>,
    /// Index of pool addressed keyed by instrument ID.
    pool_addresses: AHashMap<InstrumentId, Address>,
    /// Cancellation token for graceful shutdown of background tasks.
    cancellation_token: tokio_util::sync::CancellationToken,
}

impl HyperSyncClient {
    /// Creates a new [`HyperSyncClient`] instance for the given chain and message sender.
    ///
    /// # Errors
    ///
    /// Returns an error if the HyperSync endpoint or `ENVIO_API_TOKEN` is invalid, the token
    /// is missing, or the underlying client cannot be initialized.
    pub fn new(
        chain: SharedChain,
        tx: Option<tokio::sync::mpsc::UnboundedSender<BlockchainMessage>>,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<Self> {
        let hypersync_url = chain
            .hypersync_url
            .as_deref()
            .ok_or_else(|| ConfigError::missing_field("chain.hypersync_url"))?;
        let hypersync_url = validate_execution_endpoint(hypersync_url, "HyperSync")
            .map_err(|e| ConfigError::invalid_value("chain.hypersync_url", e.to_string()))?;

        let api_token = std::env::var(API_TOKEN_ENV).map_err(|e| match e {
            VarError::NotPresent => ConfigError::missing_field(API_TOKEN_ENV),
            VarError::NotUnicode(_) => ConfigError::invalid_format(API_TOKEN_ENV, API_TOKEN_FORMAT),
        })?;

        check_non_empty_field(API_TOKEN_ENV, &api_token)?;

        Uuid::parse_str(&api_token)
            .map_err(|_| ConfigError::invalid_format(API_TOKEN_ENV, API_TOKEN_FORMAT))?;
        let client = JsonClient::new(&hypersync_url, &api_token)
            .context("failed to create HyperSync client")?;

        Ok(Self {
            chain,
            client: Arc::new(client),
            blocks_task: TaskSlot::new(),
            blocks_cancellation_token: None,
            dex_event_tasks: AHashMap::new(),
            tx,
            pool_addresses: AHashMap::new(),
            cancellation_token,
        })
    }

    #[must_use]
    pub fn get_pool_address(&self, instrument_id: InstrumentId) -> Option<&Address> {
        self.pool_addresses.get(&instrument_id)
    }

    /// Starts, refreshes, or stops the live DEX event stream for one DEX.
    ///
    /// The stream query is open-ended (`to_block = None`) and the background task resumes from the
    /// last HyperSync `next_block` whenever the stream reaches the current indexed tip.
    /// Each distinct signature in `event_filters` becomes one log selection over its
    /// subscribed addresses, so only subscribed pool-event pairs match. Entries with
    /// empty address lists are ignored; an empty filter stops the stream.
    pub async fn update_dex_event_stream(
        &mut self,
        dex: DexType,
        event_filters: Vec<(String, Vec<Address>)>,
    ) {
        let filter = DexEventStreamFilter::new(event_filters);
        if filter.is_empty() {
            self.stop_dex_event_stream(dex).await;
            return;
        }

        if self.dex_event_tasks.get(&dex).is_some_and(|task| {
            task.filter == filter
                && task
                    .task
                    .as_ref()
                    .is_some_and(|handle| !handle.is_finished())
        }) {
            return;
        }

        let next_from_block = self.stop_dex_event_stream(dex).await;
        if self.dex_event_tasks.contains_key(&dex) {
            log::error!("Previous HyperSync DEX event stream for {dex} is still stopping");
            return;
        }

        let from_block = match next_from_block {
            Some(block) => block,
            None => match self.client.get_height().await {
                Ok(block) => block,
                Err(e) => {
                    log::error!("Failed to get HyperSync height for DEX event stream: {e}");
                    return;
                }
            },
        };

        let tx = if let Some(tx) = &self.tx {
            tx.clone()
        } else {
            log::error!("Hypersync client channel should have been initialized");
            return;
        };

        let client = Arc::clone(&self.client);
        let chain = self.chain.name;
        let Some(dex_extended) = get_dex_extended(chain, &dex) else {
            log::error!("Failed to get DEX registration for {dex} on {chain}");
            return;
        };
        let stream_token = self.cancellation_token.child_token();
        let task_token = stream_token.clone();
        let next_from_block = Arc::new(AtomicU64::new(from_block));
        let task_next_from_block = Arc::clone(&next_from_block);
        let task_filter = filter.clone();

        let mut task = TaskSlot::new();
        if let Err(e) = task.spawn(async move {
            Self::run_dex_event_stream(
                dex,
                client,
                tx,
                task_filter,
                dex_extended,
                task_next_from_block,
                task_token,
            )
            .await;
        }) {
            stream_token.cancel();
            log::error!("Failed to start HyperSync DEX event stream for {dex}: {e}");
        }

        self.dex_event_tasks.insert(
            dex,
            DexEventStreamTask {
                filter,
                next_from_block,
                cancellation_token: stream_token,
                task,
            },
        );
    }

    /// Creates a stream of contract event logs matching the specified criteria.
    ///
    /// An empty topic list matches every log at the address.
    ///
    /// # Panics
    ///
    /// Panics if a HyperSync page request fails while polling the stream.
    pub async fn request_contract_events_stream(
        &self,
        from_block: u64,
        to_block: Option<u64>,
        contract_address: &Address,
        topics: Vec<&str>,
    ) -> impl Stream<Item = PoolEventStreamItem> + use<> {
        let log_selections = backfill_log_selections(contract_address, topics);
        let query = Self::construct_query_with_log_selections(from_block, to_block, log_selections);

        let chain = self.chain.name;
        let pages = self.client.stream(query);

        async_stream::stream! {
            tokio::pin!(pages);
            while let Some(response) = pages.next().await {
                let response = response.unwrap();
                for item in pool_events_from_response(chain, response.data) {
                    yield item;
                }
            }
        }
    }

    /// Disconnects from the HyperSync service and stops all background tasks.
    pub async fn disconnect(&mut self) {
        log::debug!("Disconnecting HyperSync client");
        self.cancellation_token.cancel();

        if let Some(outcome) = finish_task(
            &mut self.blocks_task,
            Duration::from_secs(DISCONNECT_TIMEOUT_SECS),
            Duration::from_secs(DISCONNECT_TIMEOUT_SECS),
        )
        .await
        {
            match outcome {
                TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted => {}
                TaskJoinOutcome::Failed(error) => {
                    log::error!("HyperSync blocks task failed: {error}");
                }
                TaskJoinOutcome::Incomplete => {
                    log::error!("HyperSync blocks task did not stop after abort");
                }
            }
        }

        let dexes = self.dex_event_tasks.keys().copied().collect::<Vec<_>>();
        for dex in dexes {
            self.stop_dex_event_stream(dex).await;
        }

        log::debug!("HyperSync client disconnected");
    }

    /// Returns the current block
    ///
    /// # Panics
    ///
    /// Panics if the client height request fails.
    pub async fn current_block(&self) -> u64 {
        self.client.get_height().await.unwrap()
    }

    /// Creates a stream that yields blockchain blocks within the specified range.
    ///
    /// # Panics
    ///
    /// Panics if a HyperSync page request or block transformation fails while polling the stream.
    pub async fn request_blocks_stream(
        &self,
        from_block: u64,
        to_block: Option<u64>,
    ) -> impl Stream<Item = Block> {
        let query = Self::construct_block_query(from_block, to_block);
        let pages = self.client.stream(query);
        let chain = self.chain.name;

        async_stream::stream! {
            tokio::pin!(pages);
            while let Some(response) = pages.next().await {
                let response = response.unwrap();
                for received_block in response.data.into_iter().flat_map(|batch| batch.blocks) {
                    let block = transform_hypersync_block(chain, received_block).unwrap();
                    yield block;
                }
            }
        }
    }

    /// Starts a background task that continuously polls for new blockchain blocks.
    ///
    /// # Panics
    ///
    /// Panics if client height requests or block transformations fail.
    pub fn subscribe_blocks(&mut self) {
        if self.blocks_task.is_some() {
            return;
        }

        let chain = self.chain.name;
        let client = Arc::clone(&self.client);
        let tx = if let Some(tx) = &self.tx {
            tx.clone()
        } else {
            log::error!("Hypersync client channel should have been initialized");
            return;
        };

        // Create a child token that can be cancelled independently
        let blocks_token = self.cancellation_token.child_token();
        let cancellation_token = blocks_token.clone();
        self.blocks_cancellation_token = Some(blocks_token);

        if let Err(e) = self.blocks_task.spawn(async move {
            log::debug!("Starting task 'blocks_feed");

            let current_block_height = client.get_height().await.unwrap();
            let mut query = Self::construct_block_query(current_block_height, None);

            loop {
                tokio::select! {
                    () = cancellation_token.cancelled() => {
                        log::debug!("Blocks subscription task received cancellation signal");
                        break;
                    }
                    result = client.get(&query) => {
                        let response = match result {
                            Ok(response) => response,
                            Err(e) => {
                                let retryable = e.downcast_ref::<RequestError>()
                                    .filter(|e| e.is_retryable());
                                if let Some(error) = retryable {
                                    log::warn!("HyperSync block request failed at block {}, retrying: {error}", query.from_block);
                                    let delay = error.retry_delay().unwrap_or(Duration::from_secs(1));
                                    if Self::sleep_or_cancel(delay, &cancellation_token).await {
                                        continue;
                                    }
                                } else {
                                    log::error!("HyperSync block request failed: {e}");
                                }
                                break;
                            }
                        };

                        for received_block in response.data.into_iter().flat_map(|batch| batch.blocks) {
                            let block = transform_hypersync_block(chain, received_block).unwrap();
                            let msg = BlockchainMessage::Block(block);
                            if let Err(e) = tx.send(msg) {
                                log::error!("Error sending message: {e}");
                            }
                        }

                        if let Some(archive_block_height) = response.archive_height
                            && archive_block_height < response.next_block
                        {
                            while client.get_height().await.unwrap() < response.next_block {
                                tokio::select! {
                                    () = cancellation_token.cancelled() => {
                                        log::debug!("Blocks subscription task received cancellation signal during polling");
                                        return;
                                    }
                                    () = tokio::time::sleep(Duration::from_millis(
                                        BLOCK_POLLING_INTERVAL_MS,
                                    )) => {}
                                }
                            }
                        }

                        if response.next_block == query.from_block
                            && !Self::sleep_or_cancel(
                                Duration::from_millis(BLOCK_POLLING_INTERVAL_MS),
                                &cancellation_token,
                            ).await
                        {
                            break;
                        }
                        query.from_block = response.next_block;
                    }
                }
            }
        }) {
            if let Some(token) = self.blocks_cancellation_token.take() {
                token.cancel();
            }
            log::error!("Failed to start HyperSync blocks subscription task: {e}");
        }
    }

    /// Unsubscribes from new blocks by stopping the background watch task.
    pub async fn unsubscribe_blocks(&mut self) {
        if self.blocks_task.is_none() {
            return;
        }

        // Cancel only the blocks child token, not the main cancellation token
        if let Some(token) = self.blocks_cancellation_token.take() {
            token.cancel();
        }

        if let Some(outcome) = finish_task(
            &mut self.blocks_task,
            Duration::from_secs(DISCONNECT_TIMEOUT_SECS),
            Duration::from_secs(DISCONNECT_TIMEOUT_SECS),
        )
        .await
        {
            match outcome {
                TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted => {}
                TaskJoinOutcome::Failed(error) => {
                    log::error!("HyperSync blocks task failed during unsubscribe: {error}");
                }
                TaskJoinOutcome::Incomplete => {
                    log::error!("HyperSync blocks task did not stop after abort");
                }
            }
        }
        log::debug!("Unsubscribed from blocks");
    }

    /// Constructs a HyperSync query for the block fields used by NautilusTrader.
    fn construct_block_query(from_block: u64, to_block: Option<u64>) -> Query {
        Query {
            from_block,
            to_block: Self::to_hypersync_exclusive_bound(to_block),
            blocks: vec![serde_json::json!({})],
            logs: vec![],
            field_selection: FieldSelection {
                block: &[
                    "number",
                    "hash",
                    "parent_hash",
                    "miner",
                    "gas_limit",
                    "gas_used",
                    "timestamp",
                    "base_fee_per_gas",
                    "blob_gas_used",
                    "excess_blob_gas",
                ],
                log: &[],
            },
        }
    }

    fn construct_contract_events_query(
        from_block: u64,
        to_block: Option<u64>,
        event_filters: &[(String, Vec<Address>)],
    ) -> Query {
        let log_selections: Vec<serde_json::Value> = event_filters
            .iter()
            .map(|(signature, addresses)| pair_log_selection(signature, addresses))
            .collect();

        Self::construct_query_with_log_selections(from_block, to_block, log_selections)
    }

    fn construct_query_with_log_selections(
        from_block: u64,
        to_block: Option<u64>,
        log_selections: Vec<serde_json::Value>,
    ) -> Query {
        Query {
            from_block,
            to_block: Self::to_hypersync_exclusive_bound(to_block),
            blocks: vec![],
            logs: log_selections,
            field_selection: FieldSelection {
                log: &[
                    "block_number",
                    "transaction_hash",
                    "transaction_index",
                    "log_index",
                    "address",
                    "data",
                    "topic0",
                    "topic1",
                    "topic2",
                    "topic3",
                ],
                // Join block fields so callers can resolve each event's ts_event
                block: &[
                    "number",
                    "hash",
                    "parent_hash",
                    "miner",
                    "gas_limit",
                    "gas_used",
                    "timestamp",
                ],
            },
        }
    }

    fn to_hypersync_exclusive_bound(to_block: Option<u64>) -> Option<u64> {
        to_block.map(|block| block.saturating_add(1))
    }

    async fn run_dex_event_stream(
        dex: DexType,
        client: Arc<JsonClient>,
        tx: tokio::sync::mpsc::UnboundedSender<BlockchainMessage>,
        filter: DexEventStreamFilter,
        dex_extended: &'static DexExtended,
        next_from_block: Arc<AtomicU64>,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) {
        log::debug!("Starting task 'dex_event_stream' for {dex}");

        loop {
            let from_block = next_from_block.load(Ordering::Relaxed);
            Self::wait_for_stream_start_block(&client, from_block, &cancellation_token).await;
            if cancellation_token.is_cancelled() {
                break;
            }

            let query =
                Self::construct_contract_events_query(from_block, None, &filter.event_filters);

            let pages = client.stream(query);
            tokio::pin!(pages);

            let mut received_response = false;
            let mut retry_delay = Duration::from_millis(DEX_EVENT_STREAM_RETRY_DELAY_MS);

            loop {
                tokio::select! {
                    () = cancellation_token.cancelled() => {
                        log::debug!("DEX event stream task for {dex} received cancellation signal");
                        break;
                    }
                    response = pages.next() => {
                        let Some(response) = response else {
                            break;
                        };

                        let response = match response {
                            Ok(resp) => resp,
                            Err(e) => {
                                retry_delay = Self::dex_stream_retry_delay(&e);
                                if received_response {
                                    log::debug!("DEX event stream drained for {dex}: {e}");
                                } else {
                                    log::warn!("Failed to receive DEX event stream response for {dex}: {e}");
                                }
                                break;
                            }
                        };

                        received_response = true;
                        next_from_block.fetch_max(response.next_block, Ordering::Relaxed);

                        for log in response.data.into_iter().flat_map(|batch| batch.logs) {
                            Self::send_dex_event_log(&tx, dex_extended, &log);
                        }
                    }
                }
            }

            if !Self::sleep_or_cancel(retry_delay, &cancellation_token).await {
                break;
            }
        }

        log::debug!("Stopped task 'dex_event_stream' for {dex}");
    }

    async fn wait_for_stream_start_block(
        client: &JsonClient,
        from_block: u64,
        cancellation_token: &tokio_util::sync::CancellationToken,
    ) {
        loop {
            let delay = match client.get_height().await {
                Ok(height) if height >= from_block => return,
                Ok(_) => Duration::from_millis(BLOCK_POLLING_INTERVAL_MS),
                Err(e) => {
                    log::warn!("Failed to get HyperSync height for DEX event stream: {e}");
                    Self::dex_stream_retry_delay(&e)
                }
            };

            if !Self::sleep_or_cancel(delay, cancellation_token).await {
                return;
            }
        }
    }

    fn dex_stream_retry_delay(error: &anyhow::Error) -> Duration {
        error
            .downcast_ref::<RequestError>()
            .and_then(RequestError::retry_delay)
            .unwrap_or(Duration::from_millis(DEX_EVENT_STREAM_RETRY_DELAY_MS))
    }

    async fn sleep_or_cancel(
        duration: Duration,
        cancellation_token: &tokio_util::sync::CancellationToken,
    ) -> bool {
        tokio::select! {
            () = cancellation_token.cancelled() => false,
            () = tokio::time::sleep(duration) => true,
        }
    }

    fn send_dex_event_log(
        tx: &tokio::sync::mpsc::UnboundedSender<BlockchainMessage>,
        dex_extended: &DexExtended,
        log: &HypersyncLog,
    ) {
        let event_signature = match log.topics.first().and_then(|t| t.as_ref()) {
            Some(log_argument) => hex::encode_prefixed(log_argument.as_slice()),
            None => return,
        };

        let (event_name, event) = if event_signature == dex_extended.swap_created_event.as_ref() {
            (
                "swap",
                dex_extended
                    .parse_swap_event_hypersync(log)
                    .map(BlockchainMessage::SwapEvent),
            )
        } else if event_signature == dex_extended.mint_created_event.as_ref() {
            (
                "mint",
                dex_extended
                    .parse_mint_event_hypersync(log)
                    .map(BlockchainMessage::MintEvent),
            )
        } else if event_signature == dex_extended.burn_created_event.as_ref() {
            (
                "burn",
                dex_extended
                    .parse_burn_event_hypersync(log)
                    .map(BlockchainMessage::BurnEvent),
            )
        } else if event_signature == dex_extended.collect_created_event.as_ref() {
            (
                "collect",
                dex_extended
                    .parse_collect_event_hypersync(log)
                    .map(BlockchainMessage::CollectEvent),
            )
        } else if dex_extended.flash_created_event.as_deref() == Some(event_signature.as_str()) {
            (
                "flash",
                dex_extended
                    .parse_flash_event_hypersync(log)
                    .map(BlockchainMessage::FlashEvent),
            )
        } else if dex_extended.fee_protocol_update_event.as_deref()
            == Some(event_signature.as_str())
        {
            (
                "fee-protocol update",
                dex_extended
                    .parse_fee_protocol_update_event_hypersync(log)
                    .map(BlockchainMessage::FeeProtocolUpdateEvent),
            )
        } else if dex_extended.fee_protocol_collect_event.as_deref()
            == Some(event_signature.as_str())
        {
            (
                "fee-protocol collect",
                dex_extended
                    .parse_fee_protocol_collect_event_hypersync(log)
                    .map(BlockchainMessage::FeeProtocolCollectEvent),
            )
        } else {
            log::error!("Unknown event signature: {event_signature}");
            return;
        };

        match event {
            Ok(event) => {
                if let Err(e) = tx.send(event) {
                    log::error!("Failed to send {event_name} event: {e}");
                }
            }
            Err(e) => {
                log::error!("Failed to parse {event_name} with error '{e:?}' for event: {log:?}",);
            }
        }
    }

    async fn stop_dex_event_stream(&mut self, dex: DexType) -> Option<u64> {
        let task = self.dex_event_tasks.get_mut(&dex)?;
        let terminated = Self::stop_dex_event_task(dex, task).await;
        let next_from_block = task.next_from_block.load(Ordering::Relaxed);

        if terminated {
            self.dex_event_tasks.remove(&dex);
        }

        Some(next_from_block)
    }

    async fn stop_dex_event_task(dex: DexType, task: &mut DexEventStreamTask) -> bool {
        task.cancellation_token.cancel();

        let outcome = finish_task(
            &mut task.task,
            Duration::from_secs(DISCONNECT_TIMEOUT_SECS),
            Duration::from_secs(DISCONNECT_TIMEOUT_SECS),
        )
        .await;

        match outcome {
            None | Some(TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted) => true,
            Some(TaskJoinOutcome::Failed(error)) => {
                log::error!("HyperSync DEX event stream task for {dex} failed: {error}");
                true
            }
            Some(TaskJoinOutcome::Incomplete) => {
                log::error!("HyperSync DEX event stream task for {dex} did not stop after abort");
                false
            }
        }
    }
}

impl Drop for HyperSyncClient {
    fn drop(&mut self) {
        self.cancellation_token.cancel();
        if let Some(token) = self.blocks_cancellation_token.as_ref() {
            token.cancel();
        }
        self.blocks_task.abort();

        for task in self.dex_event_tasks.values_mut() {
            task.cancellation_token.cancel();
            task.task.abort();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DexEventStreamFilter {
    event_filters: Vec<(String, Vec<Address>)>,
}

impl DexEventStreamFilter {
    fn new(event_filters: Vec<(String, Vec<Address>)>) -> Self {
        // Merge pairs sharing a signature so each log can match at most one selection.
        let mut merged: Vec<(String, Vec<Address>)> = Vec::new();

        for (signature, addresses) in event_filters {
            if addresses.is_empty() {
                continue;
            }

            if let Some(existing) = merged.iter_mut().find(|(sig, _)| *sig == signature) {
                existing.1.extend(addresses);
            } else {
                merged.push((signature, addresses));
            }
        }

        for (_, addresses) in &mut merged {
            addresses.sort_unstable();
            addresses.dedup();
        }

        merged.sort_by(|a, b| a.0.cmp(&b.0));

        Self {
            event_filters: merged,
        }
    }

    fn is_empty(&self) -> bool {
        self.event_filters.is_empty()
    }
}

#[derive(Debug)]
struct DexEventStreamTask {
    filter: DexEventStreamFilter,
    next_from_block: Arc<AtomicU64>,
    cancellation_token: tokio_util::sync::CancellationToken,
    task: TaskSlot<()>,
}

/// Builds one log selection matching one signature at the given addresses.
fn pair_log_selection(signature: &str, addresses: &[Address]) -> serde_json::Value {
    serde_json::json!({
        "topics": [[signature]],
        "address": addresses
    })
}

/// Builds log selections for a single-address backfill: one selection per distinct
/// topic, or the address-only selection matching every log at the address when no
/// topics are given.
///
/// Selection order carries no meaning (the server matches selections as a set), so topics
/// are sorted to deduplicate them.
fn backfill_log_selections(
    contract_address: &Address,
    topics: Vec<&str>,
) -> Vec<serde_json::Value> {
    if topics.is_empty() {
        return vec![serde_json::json!({
            "topics": [[]],
            "address": [*contract_address],
        })];
    }

    let mut topics = topics;
    topics.sort_unstable();
    topics.dedup();
    topics
        .into_iter()
        .map(|topic| pair_log_selection(topic, &[*contract_address]))
        .collect()
}

/// Maps one HyperSync response into stream items, surfacing blocks ahead of the logs from the
/// same response so callers can cache them before converting events from those blocks.
///
/// Blocks that fail to transform are logged and skipped without dropping the response's logs.
fn pool_events_from_response(
    chain: Blockchain,
    mut batches: Vec<Batch>,
) -> Vec<PoolEventStreamItem> {
    let mut items = Vec::new();

    for block in batches.iter_mut().flat_map(|batch| batch.blocks.drain(..)) {
        match transform_hypersync_block(chain, block) {
            Ok(block) => items.push(PoolEventStreamItem::Block(block)),
            Err(e) => log::error!("Failed to transform block for timestamp: {e}"),
        }
    }

    let logs = batches.into_iter().flat_map(|batch| batch.logs);
    items.extend(logs.map(PoolEventStreamItem::Log));
    items
}

#[cfg(test)]
mod tests {
    use std::{
        str::FromStr,
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
    };

    use alloy::primitives::B256;
    #[cfg(not(madsim))]
    use nautilus_common::{clients::DataClient, live::runner::replace_data_event_sender};
    use nautilus_core::{UnixNanos, datetime::NANOSECONDS_IN_SECOND};
    use nautilus_model::defi::Chain;
    #[cfg(not(madsim))]
    use nautilus_model::identifiers::ClientId;
    use rstest::rstest;

    use super::*;
    use crate::hypersync::HypersyncBlock;
    #[cfg(not(madsim))]
    use crate::{config::BlockchainDataClientConfig, data::client::BlockchainDataClient};

    #[cfg(not(madsim))]
    const TOKEN_TEST_ENV: &str = "BLOCKCHAIN_HYPERSYNC_TOKEN_TEST";

    #[cfg(not(madsim))]
    #[rstest]
    #[case::missing(None, "missing")]
    #[case::empty(Some(""), "empty")]
    #[case::malformed(Some("not-a-uuid"), "malformed")]
    fn test_constructor_rejects_invalid_token(#[case] token: Option<&str>, #[case] expected: &str) {
        let module = module_path!().split_once("::").unwrap().1;
        let child_test = format!("{module}::hypersync_constructor_token_child");
        let executable = std::env::current_exe().unwrap();
        let mut command = std::process::Command::new(executable);
        command
            .args(["--exact", &child_test, "--ignored"])
            .env(TOKEN_TEST_ENV, expected)
            .env_remove(API_TOKEN_ENV);

        if let Some(token) = token {
            command.env(API_TOKEN_ENV, token);
        }

        let output = command.output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();

        assert_eq!(output.status.code(), Some(0), "{stdout}");
        assert!(
            stdout.contains(&format!("test {child_test} ... ok")),
            "{stdout}"
        );
    }

    #[cfg(not(madsim))]
    #[ignore = "runs only in the isolated HyperSync token test process"]
    #[tokio::test]
    async fn hypersync_constructor_token_child() {
        let Ok(case) = std::env::var(TOKEN_TEST_ENV) else {
            return;
        };

        let expected = match case.as_str() {
            "missing" => ConfigError::missing_field(API_TOKEN_ENV),
            "empty" => ConfigError::empty_field(API_TOKEN_ENV),
            "malformed" => ConfigError::invalid_format(API_TOKEN_ENV, "a UUID"),
            _ => panic!("unexpected token test case: {case}"),
        };

        let mut chain = Chain::new(Blockchain::Arbitrum, 42161);
        chain.hypersync_url = Some("https://42161.hypersync.xyz".to_string());
        let chain = Arc::new(chain);
        let error = HyperSyncClient::new(
            Arc::clone(&chain),
            None,
            tokio_util::sync::CancellationToken::new(),
        )
        .unwrap_err();
        let config = BlockchainDataClientConfig::builder()
            .chain(chain)
            .http_rpc_url("http://127.0.0.1:1".into())
            .build();
        let mut client = BlockchainDataClient::new(ClientId::from("BLOCKCHAIN"), config).unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        assert_eq!(error.downcast_ref::<ConfigError>(), Some(&expected));

        for _ in 0..2 {
            let error = client.connect().await.unwrap_err();
            assert_eq!(error.downcast_ref::<ConfigError>(), Some(&expected));
        }
    }

    fn synthetic_block(number: u64, timestamp_secs: u64) -> HypersyncBlock {
        HypersyncBlock {
            number: Some(number),
            hash: Some(
                B256::from_str(
                    "0x0000000000000000000000000000000000000000000000000000000000000001",
                )
                .unwrap(),
            ),
            parent_hash: Some(
                B256::from_str(
                    "0x0000000000000000000000000000000000000000000000000000000000000000",
                )
                .unwrap(),
            ),
            miner: Some(Address::from_str("0x0000000000000000000000000000000000000001").unwrap()),
            gas_limit: Some(21_000),
            gas_used: Some(21_000),
            timestamp: Some(timestamp_secs),
            ..Default::default()
        }
    }

    #[rstest]
    #[allow(clippy::unreadable_literal, reason = "chain IDs")]
    fn test_constructor_rejects_missing_endpoint_before_loading_token() {
        let chain = Arc::new(Chain::new(Blockchain::Saakuru, 7225878));
        let error = HyperSyncClient::new(chain, None, tokio_util::sync::CancellationToken::new())
            .unwrap_err();

        assert_eq!(
            error.downcast_ref::<ConfigError>(),
            Some(&ConfigError::missing_field("chain.hypersync_url")),
        );
    }

    #[rstest]
    fn test_constructor_rejects_remote_cleartext_before_loading_token() {
        let mut chain = Chain::new(Blockchain::Arbitrum, 42161);
        chain.hypersync_url = Some("http://localhost:8080".to_string());

        let error = HyperSyncClient::new(
            Arc::new(chain),
            None,
            tokio_util::sync::CancellationToken::new(),
        )
        .unwrap_err();

        assert_eq!(
            error.downcast_ref::<ConfigError>(),
            Some(&ConfigError::invalid_value(
                "chain.hypersync_url",
                "HyperSync endpoint must use HTTPS unless its host is a canonical loopback IP literal",
            )),
        );
    }

    #[rstest]
    fn pool_events_yields_blocks_before_logs() {
        let items = pool_events_from_response(
            Blockchain::Ethereum,
            vec![
                Batch {
                    blocks: vec![],
                    logs: vec![HypersyncLog::default()],
                },
                Batch {
                    blocks: vec![synthetic_block(12, 100)],
                    logs: vec![HypersyncLog::default()],
                },
            ],
        );

        assert_eq!(items.len(), 3);
        match &items[0] {
            PoolEventStreamItem::Block(block) => {
                assert_eq!(block.number, 12);
                assert_eq!(block.timestamp, UnixNanos::new(100 * NANOSECONDS_IN_SECOND));
            }
            other => panic!("expected Block first, was {other:?}"),
        }
        assert!(matches!(items[1], PoolEventStreamItem::Log(_)));
        assert!(matches!(items[2], PoolEventStreamItem::Log(_)));
    }

    #[rstest]
    fn pool_events_skips_unparsable_block_but_keeps_logs() {
        // A block missing required fields (gas, hash, ...) fails transform and is skipped, but
        // the response's logs must still be yielded.
        let bad_block = HypersyncBlock {
            number: Some(7),
            ..Default::default()
        };
        let items = pool_events_from_response(
            Blockchain::Ethereum,
            vec![Batch {
                blocks: vec![bad_block],
                logs: vec![HypersyncLog::default()],
            }],
        );

        assert_eq!(items.len(), 1);
        assert!(matches!(items[0], PoolEventStreamItem::Log(_)));
    }

    #[rstest]
    fn construct_block_query_converts_to_block_to_hypersync_exclusive_bound() {
        let query = HyperSyncClient::construct_block_query(10, Some(12));

        assert_eq!(query.from_block, 10);
        assert_eq!(query.to_block, Some(13));
    }

    #[rstest]
    fn construct_contract_events_query_converts_to_block_to_hypersync_exclusive_bound() {
        let address = Address::from_str("0x0000000000000000000000000000000000000001").unwrap();
        let query = HyperSyncClient::construct_contract_events_query(
            10,
            Some(12),
            &[(
                "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67".to_string(),
                vec![address],
            )],
        );

        assert_eq!(query.from_block, 10);
        assert_eq!(query.to_block, Some(13));
    }

    #[rstest]
    fn construct_contract_events_query_single_block_uses_next_block_as_exclusive_bound() {
        let address = Address::from_str("0x0000000000000000000000000000000000000001").unwrap();
        let query = HyperSyncClient::construct_contract_events_query(
            10,
            Some(10),
            &[(
                "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67".to_string(),
                vec![address],
            )],
        );

        assert_eq!(query.from_block, 10);
        assert_eq!(query.to_block, Some(11));
    }

    #[rstest]
    fn construct_contract_events_query_open_upper_bound_stays_open() {
        let address = Address::from_str("0x0000000000000000000000000000000000000001").unwrap();
        let query = HyperSyncClient::construct_contract_events_query(
            10,
            None,
            &[(
                "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67".to_string(),
                vec![address],
            )],
        );

        assert_eq!(query.from_block, 10);
        assert_eq!(query.to_block, None);
    }

    #[rstest]
    fn backfill_log_selections_deduplicate_topics() {
        let address = Address::from_str("0x0000000000000000000000000000000000000001").unwrap();

        let selections = backfill_log_selections(
            &address,
            vec![
                "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            ],
        );

        assert_eq!(
            selections,
            vec![
                serde_json::json!({
                    "topics": [["0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]],
                    "address": ["0x0000000000000000000000000000000000000001"],
                }),
                serde_json::json!({
                    "topics": [["0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"]],
                    "address": ["0x0000000000000000000000000000000000000001"],
                }),
            ]
        );
    }

    #[rstest]
    fn backfill_without_topics_keeps_address_only_selection() {
        let address = Address::from_str("0x0000000000000000000000000000000000000001").unwrap();

        let selections = backfill_log_selections(&address, vec![]);

        assert_eq!(
            selections,
            vec![serde_json::json!({
                "topics": [[]],
                "address": ["0x0000000000000000000000000000000000000001"],
            })]
        );
    }

    #[rstest]
    fn construct_contract_events_query_keeps_narrow_pairs_in_separate_selections() {
        let pool_a = Address::from_str("0x1111111111111111111111111111111111111111").unwrap();
        let pool_b = Address::from_str("0x2222222222222222222222222222222222222222").unwrap();
        let swap_sig = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";
        let mint_sig = "0x7a53080ba414158be7ec69b987b5fb7d07dee101fe85488f0853ae16239d0bde";

        let query = HyperSyncClient::construct_contract_events_query(
            10,
            None,
            &[
                (swap_sig.to_string(), vec![pool_a]),
                (mint_sig.to_string(), vec![pool_b]),
            ],
        );

        let value = serde_json::to_value(&query).expect("query serializes");
        assert_eq!(
            value["logs"],
            serde_json::json!([
                {
                    "address": ["0x1111111111111111111111111111111111111111"],
                    "topics": [[swap_sig]],
                },
                {
                    "address": ["0x2222222222222222222222222222222222222222"],
                    "topics": [[mint_sig]],
                },
            ])
        );

        // HyperSync matches a log when its address is in a selection's address
        // list and its topic0 is in that selection's topics[0], across any
        // selection, so only the subscribed pairs below may match.
        let matches = |address: &str, topic0: &str| {
            value["logs"].as_array().is_some_and(|selections| {
                selections.iter().any(|selection| {
                    selection["address"]
                        .as_array()
                        .is_some_and(|addresses| addresses.iter().any(|a| a == address))
                        && selection["topics"][0]
                            .as_array()
                            .is_some_and(|topics| topics.iter().any(|t| t == topic0))
                })
            })
        };

        assert!(matches(
            "0x1111111111111111111111111111111111111111",
            swap_sig
        ));
        assert!(matches(
            "0x2222222222222222222222222222222222222222",
            mint_sig
        ));
        assert!(!matches(
            "0x2222222222222222222222222222222222222222",
            swap_sig
        ));
        assert!(!matches(
            "0x1111111111111111111111111111111111111111",
            mint_sig
        ));
    }

    #[rstest]
    fn dex_event_stream_filter_sorts_deduplicates_and_merges_inputs() {
        let address1 = Address::from_str("0x0000000000000000000000000000000000000001").unwrap();
        let address2 = Address::from_str("0x0000000000000000000000000000000000000002").unwrap();

        let filter = DexEventStreamFilter::new(vec![
            (
                "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                vec![address2, address1, address2],
            ),
            (
                "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                vec![address2],
            ),
            (
                "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                vec![address1],
            ),
            (
                "0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".to_string(),
                vec![],
            ),
        ]);

        assert_eq!(
            filter.event_filters,
            vec![
                (
                    "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        .to_string(),
                    vec![address2],
                ),
                (
                    "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                        .to_string(),
                    vec![address1, address2],
                ),
            ]
        );
    }

    #[rstest]
    fn dex_event_stream_filter_requires_pairs_with_addresses() {
        let address = Address::from_str("0x0000000000000000000000000000000000000001").unwrap();

        assert!(DexEventStreamFilter::new(vec![]).is_empty());
        assert!(DexEventStreamFilter::new(vec![("0x01".to_string(), vec![])]).is_empty());
        assert!(!DexEventStreamFilter::new(vec![("0x01".to_string(), vec![address])]).is_empty());
    }

    #[tokio::test]
    async fn stop_dex_event_task_cancels_and_awaits_task() {
        let cancellation_token = tokio_util::sync::CancellationToken::new();
        let task_token = cancellation_token.clone();
        let next_from_block = Arc::new(AtomicU64::new(42));
        let task_next_from_block = Arc::clone(&next_from_block);

        let task = tokio::spawn(async move {
            task_token.cancelled().await;
            task_next_from_block.store(99, Ordering::Relaxed);
        });
        let stream_task = DexEventStreamTask {
            filter: DexEventStreamFilter::new(vec![]),
            next_from_block,
            cancellation_token,
            task: TaskSlot::from_handle(task),
        };
        let mut stream_task = stream_task;

        let terminated =
            HyperSyncClient::stop_dex_event_task(DexType::UniswapV3, &mut stream_task).await;

        assert!(terminated);
        assert_eq!(stream_task.next_from_block.load(Ordering::Relaxed), 99);
        assert!(stream_task.task.is_none());
    }
}
