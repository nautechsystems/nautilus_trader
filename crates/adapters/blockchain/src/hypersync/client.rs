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
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    HypersyncLog,
    transform::transform_hypersync_block,
    wire::{Batch, FieldSelection, JsonClient, MissingHeight, Query, RequestError},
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

// Delay after a DEX stream reaches the indexed tip or a request fails without a server reset
const STREAM_RETRY_DELAY: Duration = Duration::from_secs(1);

// DEX cursor until the stream resolves its start height; no block number reaches this value
const DEX_CURSOR_UNRESOLVED: u64 = u64::MAX;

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
    tx: Option<HyperSyncSender>,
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
            tx: tx.map(HyperSyncSender::Blockchain),
            pool_addresses: AHashMap::new(),
            cancellation_token,
        })
    }

    pub(crate) fn set_live_sender(
        &mut self,
        tx: tokio::sync::mpsc::UnboundedSender<HyperSyncMessage>,
    ) {
        self.tx = Some(HyperSyncSender::Live(tx));
    }

    #[must_use]
    pub fn get_pool_address(&self, instrument_id: InstrumentId) -> Option<&Address> {
        self.pool_addresses.get(&instrument_id)
    }

    /// Starts, refreshes, or stops the live DEX event stream for one DEX.
    ///
    /// The stream query is open-ended (`to_block = None`) and the background task resumes from the
    /// last HyperSync `next_block` whenever the stream reaches the current indexed tip. Without a
    /// saved cursor, the stream starts at the current indexed height, and the task retries a failed
    /// height request.
    ///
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

        let blocks_subscription = self.blocks_cancellation_token.clone();
        if matches!(tx, HyperSyncSender::Live(_)) && blocks_subscription.is_none() {
            log::error!("Cannot start HyperSync DEX event stream for {dex} without a block feed");
            return;
        }

        let stream_token = self.cancellation_token.child_token();
        let task_token = stream_token.clone();

        let next_from_block = Arc::new(AtomicU64::new(
            next_from_block.unwrap_or(DEX_CURSOR_UNRESOLVED),
        ));

        let task_next_from_block = Arc::clone(&next_from_block);
        let task_filter = filter.clone();

        let mut task = TaskSlot::new();
        if let Err(e) = task.spawn(async move {
            Self::run_dex_event_stream(
                client,
                tx,
                task_filter,
                dex_extended,
                task_next_from_block,
                blocks_subscription,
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
        self.contract_events_stream(
            from_block,
            to_block,
            contract_address,
            topics,
            MissingHeight::Zero,
        )
        .map(|item| item.unwrap())
    }

    pub(crate) fn try_request_contract_events_stream(
        &self,
        from_block: u64,
        to_block: Option<u64>,
        contract_address: &Address,
        topics: Vec<&str>,
    ) -> impl Stream<Item = anyhow::Result<PoolEventStreamItem>> + use<> {
        self.contract_events_stream(
            from_block,
            to_block,
            contract_address,
            topics,
            MissingHeight::Error,
        )
    }

    fn contract_events_stream(
        &self,
        from_block: u64,
        to_block: Option<u64>,
        contract_address: &Address,
        topics: Vec<&str>,
        missing_height: MissingHeight,
    ) -> impl Stream<Item = anyhow::Result<PoolEventStreamItem>> + use<> {
        let log_selections = backfill_log_selections(contract_address, topics);
        let query =
            Self::construct_query_with_log_selections(from_block, to_block, log_selections, false);

        let chain = self.chain.name;
        let pages = self.client.stream(query, missing_height);

        async_stream::try_stream! {
            tokio::pin!(pages);
            while let Some(response) = pages.next().await {
                let response = response?;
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

    /// Returns the current HyperSync archive height.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response has no height.
    pub async fn current_block(&self) -> anyhow::Result<u64> {
        self.client.get_height().await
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
        self.blocks_stream(from_block, to_block, MissingHeight::Zero)
            .map(|block| block.unwrap())
    }

    pub(crate) fn try_request_blocks_stream(
        &self,
        from_block: u64,
        to_block: Option<u64>,
    ) -> impl Stream<Item = anyhow::Result<Block>> + use<> {
        self.blocks_stream(from_block, to_block, MissingHeight::Error)
    }

    fn blocks_stream(
        &self,
        from_block: u64,
        to_block: Option<u64>,
        missing_height: MissingHeight,
    ) -> impl Stream<Item = anyhow::Result<Block>> + use<> {
        let query = Self::construct_block_query(from_block, to_block);
        let pages = self.client.stream(query, missing_height);
        let chain = self.chain.name;

        async_stream::try_stream! {
            tokio::pin!(pages);
            while let Some(response) = pages.next().await {
                let response = response?;
                for received_block in response.data.into_iter().flat_map(|batch| batch.blocks) {
                    let block = transform_hypersync_block(chain, received_block)?;
                    yield block;
                }
            }
        }
    }

    /// Starts a background task that continuously polls for new blockchain blocks.
    ///
    /// The task retries a failed height or block request and resumes at the same block. It skips a
    /// block that lacks a required field or has an out-of-range timestamp. Failures do not stop the
    /// task; unsubscribing, disconnecting, dropping the client, or cancelling the client's
    /// cancellation token stops it.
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

        if let Err(e) = self.blocks_task.spawn(Self::run_block_stream(
            chain,
            client,
            tx,
            cancellation_token,
        )) {
            if let Some(token) = self.blocks_cancellation_token.take() {
                token.cancel();
            }
            log::error!("Failed to start HyperSync blocks subscription task: {e}");
        }
    }

    pub(crate) fn blocks_subscription(&self) -> Option<&CancellationToken> {
        self.blocks_cancellation_token.as_ref()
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
        include_log_block_hash: bool,
    ) -> Query {
        let log_selections: Vec<serde_json::Value> = event_filters
            .iter()
            .map(|(signature, addresses)| pair_log_selection(signature, addresses))
            .collect();

        Self::construct_query_with_log_selections(
            from_block,
            to_block,
            log_selections,
            include_log_block_hash,
        )
    }

    fn construct_query_with_log_selections(
        from_block: u64,
        to_block: Option<u64>,
        log_selections: Vec<serde_json::Value>,
        include_log_block_hash: bool,
    ) -> Query {
        const LOG_FIELDS: &[&str] = &[
            "block_hash",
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
        ];

        let log_fields = if include_log_block_hash {
            LOG_FIELDS
        } else {
            &LOG_FIELDS[1..]
        };

        Query {
            from_block,
            to_block: Self::to_hypersync_exclusive_bound(to_block),
            blocks: vec![],
            logs: log_selections,
            field_selection: FieldSelection {
                log: log_fields,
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

    async fn run_block_stream(
        chain: Blockchain,
        client: Arc<JsonClient>,
        tx: HyperSyncSender,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) {
        log::debug!("Starting task 'blocks_feed");

        let Some(current_block_height) =
            Self::wait_for_height(&client, 0, &cancellation_token).await
        else {
            return;
        };

        let mut query = Self::construct_block_query(current_block_height, None);
        tx.send_block_page(
            std::iter::empty(),
            Some(current_block_height),
            &cancellation_token,
        );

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
                            log::warn!("HyperSync block request failed at block {}, retrying: {e}", query.from_block);
                            let delay = Self::stream_retry_delay(&e);
                            if Self::sleep_or_cancel(delay, &cancellation_token).await {
                                continue;
                            }
                            break;
                        }
                    };

                    let blocks = response.data.into_iter().flat_map(|batch| batch.blocks)
                        .filter_map(|received_block| {
                            match transform_hypersync_block(chain, received_block) {
                                Ok(block) => Some(block),
                                Err(e) => {
                                    log::error!("Skipping HyperSync block in the page from block {}: {e}", query.from_block);
                                    None
                                }
                            }
                        });
                    let progress = (response.next_block > query.from_block).then_some(response.next_block);
                    tx.send_block_page(blocks, progress, &cancellation_token);

                    if let Some(archive_block_height) = response.archive_height
                        && archive_block_height < response.next_block
                        && Self::wait_for_height(&client, response.next_block, &cancellation_token)
                            .await
                            .is_none()
                    {
                        log::debug!("Blocks subscription task received cancellation signal during polling");
                        return;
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
    }

    async fn run_dex_event_stream(
        client: Arc<JsonClient>,
        tx: HyperSyncSender,
        filter: DexEventStreamFilter,
        dex_extended: &'static DexExtended,
        next_from_block: Arc<AtomicU64>,
        blocks_subscription: Option<CancellationToken>,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) {
        let dex = dex_extended.dex.name;
        log::debug!("Starting task 'dex_event_stream' for {dex}");

        loop {
            let cursor = Some(next_from_block.load(Ordering::Relaxed))
                .filter(|&block| block != DEX_CURSOR_UNRESOLVED);

            let Some(height) =
                Self::wait_for_height(&client, cursor.unwrap_or(0), &cancellation_token).await
            else {
                break;
            };

            let from_block = cursor.unwrap_or_else(|| {
                next_from_block.store(height, Ordering::Relaxed);
                height
            });

            let query = Self::construct_contract_events_query(
                from_block,
                None,
                &filter.event_filters,
                matches!(tx, HyperSyncSender::Live(_)),
            );

            let pages = client.stream(query, MissingHeight::Error);
            tokio::pin!(pages);

            let mut received_response = false;
            let mut retry_delay = STREAM_RETRY_DELAY;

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
                                retry_delay = Self::stream_retry_delay(&e);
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
                            Self::send_dex_event_log(&tx, dex_extended, &log, blocks_subscription.as_ref());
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

    async fn wait_for_height(
        client: &JsonClient,
        min_height: u64,
        cancellation_token: &tokio_util::sync::CancellationToken,
    ) -> Option<u64> {
        loop {
            let result = tokio::select! {
                () = cancellation_token.cancelled() => return None,
                result = client.get_height() => result,
            };

            let delay = match result {
                Ok(height) if height >= min_height => return Some(height),
                Ok(_) => Duration::from_millis(BLOCK_POLLING_INTERVAL_MS),
                Err(e) => {
                    log::warn!("Failed to get HyperSync height, retrying: {e:#}");
                    Self::stream_retry_delay(&e)
                }
            };

            if !Self::sleep_or_cancel(delay, cancellation_token).await {
                return None;
            }
        }
    }

    fn stream_retry_delay(error: &anyhow::Error) -> Duration {
        error
            .downcast_ref::<RequestError>()
            .and_then(RequestError::retry_delay)
            .unwrap_or(STREAM_RETRY_DELAY)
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
        tx: &HyperSyncSender,
        dex_extended: &DexExtended,
        log: &HypersyncLog,
        subscription: Option<&CancellationToken>,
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
                if !tx.send_event(event, subscription) {
                    log::error!("Failed to send {event_name} event, receiver closed");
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

#[derive(Debug)]
pub(crate) enum HyperSyncMessage {
    Data {
        message: BlockchainMessage,
        subscription: CancellationToken,
    },
    Block {
        block: Option<Block>,
        repeated: Vec<Block>,
        next_block: Option<u64>,
        subscription: CancellationToken,
    },
}

#[derive(Clone, Debug)]
enum HyperSyncSender {
    Blockchain(tokio::sync::mpsc::UnboundedSender<BlockchainMessage>),
    Live(tokio::sync::mpsc::UnboundedSender<HyperSyncMessage>),
}

impl HyperSyncSender {
    fn send_block_page(
        &self,
        blocks: impl Iterator<Item = Block>,
        next_block: Option<u64>,
        subscription: &CancellationToken,
    ) {
        match self {
            Self::Blockchain(tx) => {
                for block in blocks {
                    if tx.send(BlockchainMessage::Block(block)).is_err() {
                        log::error!("Failed to send HyperSync block, receiver closed");
                    }
                }
            }
            Self::Live(tx) => {
                let mut blocks: Vec<_> = blocks.collect();
                blocks.sort_by_key(|block| block.number);
                let mut blocks = blocks.into_iter().peekable();
                if blocks.peek().is_none() {
                    if next_block.is_some() {
                        Self::send_block(tx, None, Vec::new(), next_block, subscription);
                    }

                    return;
                }

                while let Some(block) = blocks.next() {
                    let mut repeated = Vec::new();
                    while let Some(entry) = blocks.next_if(|entry| entry.number == block.number) {
                        repeated.push(entry);
                    }

                    let progress = next_block.map(|page_end| {
                        blocks
                            .peek()
                            .map_or(page_end, |next| next.number.min(page_end))
                    });

                    Self::send_block(tx, Some(block), repeated, progress, subscription);
                }
            }
        }
    }

    fn send_block(
        tx: &tokio::sync::mpsc::UnboundedSender<HyperSyncMessage>,
        block: Option<Block>,
        repeated: Vec<Block>,
        next_block: Option<u64>,
        subscription: &CancellationToken,
    ) {
        let message = HyperSyncMessage::Block {
            block,
            repeated,
            next_block,
            subscription: subscription.clone(),
        };

        if tx.send(message).is_err() {
            log::error!("Failed to send HyperSync block or progress, receiver closed");
        }
    }

    fn send_event(
        &self,
        message: BlockchainMessage,
        subscription: Option<&CancellationToken>,
    ) -> bool {
        match self {
            Self::Blockchain(tx) => tx.send(message).is_ok(),
            Self::Live(tx) => subscription.is_some_and(|subscription| {
                let data = HyperSyncMessage::Data {
                    message,
                    subscription: subscription.clone(),
                };

                tx.send(data).is_ok()
            }),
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
            true,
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
            true,
        );

        assert_eq!(query.from_block, 10);
        assert_eq!(query.to_block, Some(11));
    }

    #[rstest]
    #[case::adapter(true)]
    #[case::legacy(false)]
    fn construct_contract_events_query_open_upper_bound_stays_open(
        #[case] include_log_block_hash: bool,
    ) {
        let address = Address::from_str("0x0000000000000000000000000000000000000001").unwrap();
        let query = HyperSyncClient::construct_contract_events_query(
            10,
            None,
            &[(
                "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67".to_string(),
                vec![address],
            )],
            include_log_block_hash,
        );

        assert_eq!(query.from_block, 10);
        assert_eq!(query.to_block, None);
        assert_eq!(
            query.field_selection.log.contains(&"block_hash"),
            include_log_block_hash
        );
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
            true,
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

    #[cfg(not(madsim))]
    mod live_streams {
        use std::{cell::Cell, collections::BTreeSet, sync::Once};

        use alloy::primitives::address;
        use axum::{
            Json, Router,
            body::to_bytes,
            extract::{Request, State},
            http::StatusCode,
            response::{IntoResponse, Response},
        };
        use nautilus_model::defi::{PoolIdentifier, Token};
        use serde_json::{Value, json};
        use tokio::{sync::oneshot, time::Instant};
        use ustr::Ustr;

        use super::*;
        use crate::{
            cache::{
                BlockchainCache, database::tests::test_pool_options,
                tests::connect_cache_test_database_with_options,
            },
            contracts::erc20::Erc20Contract,
            exchanges::get_dex_extended,
            hypersync::wire::{
                Page,
                tests::{TOKEN, json_client_with_retries},
            },
            rpc::http::BlockchainHttpRpcClient,
            services::PoolDiscoveryService,
        };

        const DEX: DexType = DexType::PancakeSwapV3;

        thread_local! {
            static RETRY_STARTED: Cell<Option<oneshot::Sender<Instant>>> = const { Cell::new(None) };
        }

        struct RetryLogger;

        impl log::Log for RetryLogger {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                module_path!().strip_suffix("::tests::live_streams") == Some(metadata.target())
            }

            fn log(&self, record: &log::Record<'_>) {
                if self.enabled(record.metadata())
                    && record
                        .args()
                        .to_string()
                        .ends_with("HyperSync returned HTTP 429")
                    && let Some(started) = RETRY_STARTED.take()
                {
                    let _ = started.send(Instant::now());
                }
            }

            fn flush(&self) {}
        }

        enum CancelDuring {
            Height,
            Request,
            Reset,
        }

        enum DiscoveryExit {
            Success,
            MalformedLog,
            InvalidWireTopic,
            MissingBlockNumber,
            Cancelled,
            RequestError,
        }

        #[rstest]
        #[tokio::test(start_paused = true)]
        async fn test_stream_waits_for_server_reset() {
            let reset_after = Duration::from_secs(4);

            let error = RequestError::Status {
                status: 429,
                retry_after: Some(reset_after),
            };

            let cancel = tokio_util::sync::CancellationToken::new();
            let delay = HyperSyncClient::stream_retry_delay(&error.into());

            let started = Instant::now();
            assert!(HyperSyncClient::sleep_or_cancel(delay, &cancel).await);
            assert_eq!(started.elapsed(), reset_after);
        }

        #[rstest]
        #[case::blocks(true)]
        #[case::contract_events(false)]
        #[tokio::test]
        async fn single_block_stream_returns_missing_fallback_height_error(#[case] blocks: bool) {
            let (url, mut requests, server) = start_loopback_server().await;

            let client = loopback_height_client(&url);
            let mut stream: std::pin::Pin<Box<dyn Stream<Item = anyhow::Result<()>>>> = if blocks {
                let stream = client.try_request_blocks_stream(40, Some(40));
                Box::pin(stream.map(|block| block.map(|_| ())))
            } else {
                let stream = client.try_request_contract_events_stream(
                    40,
                    Some(40),
                    &Address::ZERO,
                    Vec::new(),
                );
                Box::pin(stream.map(|event| event.map(|_| ())))
            };

            let drive = async {
                let query = requests.recv().await.unwrap();
                assert_eq!(query.path, "/query");
                assert_eq!(query.body["from_block"], 40);
                assert_eq!(query.body["to_block"], 41);
                query.reply(Json(json!({"next_block": 40, "data": []})));
                request(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({})));
            };

            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(stream.next(), drive)
            })
            .await
            .unwrap();

            let error = result.unwrap().unwrap_err();

            assert_eq!(
                error.to_string(),
                "HyperSync height response is missing height"
            );
            assert!(stream.next().await.is_none());
            server.abort();
        }

        #[rstest]
        #[case::success(DiscoveryExit::Success, 185)]
        #[case::malformed_log(DiscoveryExit::MalformedLog, 183)]
        #[case::invalid_wire_topic(DiscoveryExit::InvalidWireTopic, 183)]
        #[case::missing_block_number(DiscoveryExit::MissingBlockNumber, 183)]
        #[case::cancelled(DiscoveryExit::Cancelled, 183)]
        #[case::request_error(DiscoveryExit::RequestError, 183)]
        #[tokio::test]
        async fn pool_discovery_preserves_session_settings_and_checkpoints_only_on_success(
            #[case] exit: DiscoveryExit,
            #[case] expected_checkpoint: u64,
        ) {
            let startup_options = [("synchronous_commit", "on"), ("work_mem", "4MB")];

            let pool_options = test_pool_options().after_connect(|connection, _| {
                Box::pin(async move {
                    sqlx::raw_sql("SET synchronous_commit TO remote_apply; SET work_mem TO '7MB'")
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            });

            let Some((database, schema)) =
                connect_cache_test_database_with_options(&startup_options, pool_options)
                    .await
                    .unwrap()
            else {
                return;
            };

            let (url, mut requests, server) = start_loopback_server().await;
            let client = loopback_height_client(&url);
            let chain = Arc::clone(&client.chain);
            let dex = get_dex_extended(chain.name, &DexType::UniswapV3).unwrap();
            let rpc_client = BlockchainHttpRpcClient::new(url.clone(), None, None).unwrap();
            let contract = Erc20Contract::new(Arc::new(rpc_client), true);
            let config = BlockchainDataClientConfig::builder()
                .chain(Arc::clone(&chain))
                .http_rpc_url(url.into())
                .build();
            let cancel = CancellationToken::new();
            let mut cache = BlockchainCache::new(Arc::clone(&chain));
            cache.database = Some(database.clone());
            cache.add_dex(Arc::clone(&dex.dex)).await.unwrap();
            let token0_address = address!("0x2e5353426c89f4ecd52d1036da822d47e73376c4");
            let token1_address = address!("0x838930cfe7502dd36b0b1ebbef8001fbf94f3bfb");

            let token0 = Token::new(
                Arc::clone(&chain),
                token0_address,
                "Token 0".into(),
                "T0".into(),
                6,
            );

            let token1 = Token::new(
                Arc::clone(&chain),
                token1_address,
                "Token 1".into(),
                "T1".into(),
                18,
            );

            cache.add_tokens_batch(vec![token0, token1]).await.unwrap();
            cache
                .update_dex_last_synced_block(&dex.dex.name, 183)
                .await
                .unwrap();
            let settings_before = database.session_settings().await;

            let mut service = PoolDiscoveryService::new(
                chain,
                &mut cache,
                &contract,
                &client,
                cancel.clone(),
                config,
            );

            let drive = async {
                let query = requests.recv().await.unwrap();
                assert_eq!(query.path, "/query");
                assert_eq!(query.body["from_block"], 184);
                assert_eq!(query.body["to_block"], 186);

                match exit {
                    DiscoveryExit::Success
                    | DiscoveryExit::MalformedLog
                    | DiscoveryExit::InvalidWireTopic
                    | DiscoveryExit::MissingBlockNumber => {
                        let page = pool_creation_page(&exit);
                        query.reply(Json(page));
                    }
                    DiscoveryExit::Cancelled => {
                        cancel.cancel();
                        return Some(query);
                    }
                    DiscoveryExit::RequestError => query.reply(StatusCode::UNAUTHORIZED),
                }

                None
            };

            let (result, pending) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(service.sync_pools(dex, 0, Some(185), false), drive)
            })
            .await
            .unwrap();

            drop(pending);

            let checkpoint = cache
                .get_dex_last_synced_block(&dex.dex.name)
                .await
                .unwrap();
            let settings_after = database.session_settings().await;
            let pool_identifier =
                PoolIdentifier::Address(Ustr::from("0xB9Fc136980D98C034a529AadbD5651c087365D5f"));
            let pool = cache.get_pool(&pool_identifier);
            server.abort();
            schema.cleanup().await.unwrap();

            assert_eq!(checkpoint, Some(expected_checkpoint));
            let expected_settings =
                BTreeSet::from([("remote_apply".to_string(), "7MB".to_string())]);
            assert_eq!(settings_before, expected_settings);
            assert_eq!(settings_after, expected_settings);

            let pool = pool.map(|pool| {
                (
                    pool.token0.address,
                    pool.token1.address,
                    pool.fee,
                    pool.tick_spacing,
                )
            });

            let expected_pool = matches!(exit, DiscoveryExit::Success).then_some((
                token0_address,
                token1_address,
                Some(3_000),
                Some(60),
            ));
            assert_eq!(pool, expected_pool);

            match exit {
                DiscoveryExit::Success => result.unwrap(),
                DiscoveryExit::MalformedLog => {
                    let error = result.unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        format!(
                            "failed to parse HyperSync pool creation log for {} on {} at block 185",
                            dex.dex.name, dex.dex.chain.name
                        )
                    );
                    assert_eq!(
                        error.root_cause().to_string(),
                        "Pool created event data too short: expected at least 64 bytes, was 3"
                    );
                }
                DiscoveryExit::InvalidWireTopic => {
                    let error = result.unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        format!(
                            "failed to read HyperSync pool creation stream for {} on {} in range [184, 185]",
                            dex.dex.name, dex.dex.chain.name
                        )
                    );

                    let Some(RequestError::Decode(cause)) = error.downcast_ref() else {
                        panic!("Expected HyperSync decode error, was {error:#}");
                    };

                    assert_eq!(
                        cause.to_string().split(" at line ").next(),
                        Some("invalid string length")
                    );
                }
                DiscoveryExit::MissingBlockNumber => {
                    let error = result.unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        format!(
                            "failed to read block number for {} pool creation log on {} in HyperSync range [184, 185]",
                            dex.dex.name, dex.dex.chain.name
                        )
                    );
                    assert_eq!(
                        error.root_cause().to_string(),
                        "Missing block number in the log"
                    );
                }
                DiscoveryExit::Cancelled => {
                    assert_eq!(result.unwrap_err().to_string(), "Sync cancelled");
                }
                DiscoveryExit::RequestError => {
                    assert_eq!(
                        result.unwrap_err().root_cause().to_string(),
                        "HyperSync returned HTTP 401"
                    );
                }
            }
        }

        fn pool_creation_page(exit: &DiscoveryExit) -> Value {
            let mut page: Value = serde_json::from_str(include_str!(
                "../../test_data/hypersync/arbitrum_uniswap_v3_pool_created_page.json"
            ))
            .unwrap();
            let log = &mut page["data"][0]["logs"][0];
            match exit {
                DiscoveryExit::MalformedLog => log["data"] = json!("0x010203"),
                DiscoveryExit::InvalidWireTopic => log["topic0"] = json!("0x01"),
                DiscoveryExit::MissingBlockNumber => {
                    log.as_object_mut().unwrap().remove("block_number");
                }
                _ => {}
            }

            page
        }

        #[rstest]
        #[case::empty_single_block(Some(40), &[])]
        #[case::open_ended_page(None, &[40])]
        #[tokio::test]
        async fn public_stream_preserves_missing_fallback_height(
            #[case] to_block: Option<u64>,
            #[case] expected: &[u64],
            #[values(false, true)] contract_events: bool,
        ) {
            let (url, mut requests, server) = start_loopback_server().await;
            let client = loopback_height_client(&url);

            let drive = async {
                let query = requests.recv().await.unwrap();
                assert_eq!(query.path, "/query");
                assert_eq!(query.body["from_block"], 40);
                assert_eq!(
                    query.body.get("to_block").and_then(Value::as_u64),
                    to_block.map(|end| end + 1)
                );

                let response = if to_block.is_some() {
                    json!({"next_block": 40, "data": []})
                } else {
                    let (mut page, _, _) = fee_protocol_page();
                    page.as_object_mut().unwrap().remove("archive_height");
                    page["data"][0].as_object_mut().unwrap().remove("logs");
                    page
                };

                query.reply(Json(response));
                request(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({})));
            };

            let collect = async {
                if contract_events {
                    client
                        .request_contract_events_stream(40, to_block, &Address::ZERO, Vec::new())
                        .await
                        .map(|item| match item {
                            PoolEventStreamItem::Block(block) => block.number,
                            PoolEventStreamItem::Log(_) => panic!("expected only block metadata"),
                        })
                        .collect::<Vec<_>>()
                        .await
                } else {
                    client
                        .request_blocks_stream(40, to_block)
                        .await
                        .map(|block| block.number)
                        .collect::<Vec<_>>()
                        .await
                }
            };

            let (blocks, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(collect, drive)
            })
            .await
            .unwrap();

            assert_eq!(blocks, expected);
            server.abort();
        }

        fn loopback_height_client(url: &str) -> HyperSyncClient {
            HyperSyncClient {
                chain: Arc::new(Chain::new(Blockchain::Arbitrum, 42161)),
                client: Arc::new(json_client_with_retries(&url.parse().unwrap(), 0)),
                blocks_task: TaskSlot::new(),
                blocks_cancellation_token: None,
                dex_event_tasks: AHashMap::new(),
                tx: None,
                pool_addresses: AHashMap::new(),
                cancellation_token: CancellationToken::new(),
            }
        }

        #[rstest]
        fn live_block_page_advances_after_last_entry_at_each_height() {
            let (response, _, _) = fee_protocol_page();
            let page: Page = serde_json::from_value(response).unwrap();
            let block = page.data[0].blocks[0];
            let repeated_hash = B256::repeat_byte(0x22);

            let repeated = HypersyncBlock {
                hash: Some(repeated_hash),
                ..block
            };

            let later = HypersyncBlock {
                number: Some(42),
                ..block
            };

            let expected = [
                (
                    40,
                    42,
                    block.hash.unwrap().to_string(),
                    vec![repeated_hash.to_string()],
                ),
                (42, 45, block.hash.unwrap().to_string(), vec![]),
            ];

            let blocks = [later, block, repeated]
                .into_iter()
                .map(|block| transform_hypersync_block(Blockchain::Arbitrum, block).unwrap());
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            HyperSyncSender::Live(tx).send_block_page(blocks, Some(45), &CancellationToken::new());

            let actual: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
                .map(|message| match message {
                    HyperSyncMessage::Block {
                        block: Some(block),
                        repeated,
                        next_block: Some(progress),
                        ..
                    } => {
                        let hashes = repeated.into_iter().map(|entry| entry.hash).collect();
                        (block.number, progress, block.hash, hashes)
                    }
                    _ => panic!("expected a block height with progress, received {message:?}"),
                })
                .collect();

            assert_eq!(actual, expected);
        }

        #[rstest]
        #[case::blocks(true)]
        #[case::dex_events(false)]
        #[tokio::test(start_paused = true)]
        async fn live_stream_retries_at_the_same_cursor_and_cancels(
            #[case] blocks: bool,
            #[values(CancelDuring::Height, CancelDuring::Request, CancelDuring::Reset)]
            cancel_during: CancelDuring,
        ) {
            static INSTALL_LOGGER: Once = Once::new();
            INSTALL_LOGGER.call_once(|| {
                log::set_logger(&RetryLogger).unwrap();
                log::set_max_level(log::LevelFilter::Debug);
            });

            let clock = spawn_virtual_clock();
            let (url, mut requests, server) = start_loopback_server().await;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

            let client = Arc::new(json_client_with_retries(&url.parse().unwrap(), 1));
            let cancel = tokio_util::sync::CancellationToken::new();
            let (page, signature, pool) = fee_protocol_page();

            let stream = if blocks {
                tokio::spawn(HyperSyncClient::run_block_stream(
                    Blockchain::Arbitrum,
                    client,
                    HyperSyncSender::Blockchain(tx),
                    cancel.clone(),
                ))
            } else {
                tokio::spawn(HyperSyncClient::run_dex_event_stream(
                    client,
                    HyperSyncSender::Blockchain(tx),
                    DexEventStreamFilter::new(vec![(signature.clone(), vec![pool])]),
                    get_dex_extended(Blockchain::Arbitrum, &DEX).unwrap(),
                    Arc::new(AtomicU64::new(40)),
                    None,
                    cancel.clone(),
                ))
            };

            let drive = async {
                request(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({"height": 40})));
                request(&mut requests, "/query", Some(40))
                    .await
                    .reply(Json(page));
                request(&mut requests, "/query", Some(41))
                    .await
                    .reply(StatusCode::SERVICE_UNAVAILABLE);

                let reset_started = request(&mut requests, "/query", Some(41))
                    .await
                    .reply_rate_limit("1")
                    .await;
                let reset_delay = Duration::from_secs(2);

                if !blocks {
                    let height = request(&mut requests, "/height", None).await;
                    assert!(height.at.duration_since(reset_started) >= reset_delay);
                    height.reply(Json(json!({"height": 43})));
                }

                let recovered = request(&mut requests, "/query", Some(41)).await;
                assert!(
                    recovered.at.duration_since(reset_started) >= reset_delay,
                    "the live stream must wait for the final server reset",
                );

                if blocks {
                    assert_eq!(recovered.body["blocks"], json!([{}]));
                    assert!(recovered.body.get("logs").is_none());
                } else {
                    assert_eq!(
                        recovered.body["logs"],
                        json!([{"address": [pool], "topics": [[signature]]}]),
                    );
                    assert!(recovered.body.get("blocks").is_none());
                }

                recovered.reply(Json(json!({
                    "archive_height": 43, "next_block": 44, "data": [],
                })));

                let polled = request(&mut requests, "/height", None).await;
                if matches!(cancel_during, CancelDuring::Height) {
                    return Some(polled);
                }

                polled.reply(Json(json!({"height": 43})));
                request(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({"height": 44})));

                let pending = request(&mut requests, "/query", Some(44)).await;
                if matches!(cancel_during, CancelDuring::Reset) {
                    pending.reply(StatusCode::SERVICE_UNAVAILABLE);
                    request(&mut requests, "/query", Some(44))
                        .await
                        .reply_rate_limit("7")
                        .await;
                    return None;
                }

                Some(pending)
            };

            let pending = tokio::time::timeout(Duration::from_secs(10), drive)
                .await
                .unwrap();

            match rx.try_recv().unwrap() {
                BlockchainMessage::Block(block) if blocks => {
                    assert_eq!(block.number, 40);
                    assert_eq!(block.timestamp, UnixNanos::new(256 * NANOSECONDS_IN_SECOND));
                }
                BlockchainMessage::FeeProtocolUpdateEvent(event) if !blocks => {
                    assert_eq!(event.block_number, 40);
                    assert_eq!(event.pool_identifier.to_address().unwrap(), pool);
                    assert_eq!(
                        (event.fee_protocol0_new, event.fee_protocol1_new),
                        (1000, 4000)
                    );
                }
                event => panic!("unexpected blockchain message: {event:?}"),
            }

            assert!(matches!(
                rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));

            cancel.cancel();
            tokio::time::timeout(Duration::from_secs(2), stream)
                .await
                .unwrap()
                .unwrap();
            assert!(requests.try_recv().is_err());
            drop(pending);
            server.abort();
            clock.abort();
        }

        #[rstest]
        #[tokio::test(start_paused = true)]
        async fn block_stream_recovers_from_height_request_and_block_failures() {
            let clock = spawn_virtual_clock();
            let (url, mut requests, server) = start_loopback_server().await;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let client = Arc::new(json_client_with_retries(&url.parse().unwrap(), 1));
            let cancel = tokio_util::sync::CancellationToken::new();

            let stream = tokio::spawn(HyperSyncClient::run_block_stream(
                Blockchain::Arbitrum,
                client,
                HyperSyncSender::Live(tx),
                cancel.clone(),
            ));

            let (mut page, _, _) = fee_protocol_page();
            let block = page["data"][0]["blocks"][0].take();
            page["data"][0]["blocks"] = json!([block, {"number": 41}]);
            page["archive_height"] = json!(41);
            page["next_block"] = json!(42);

            let drive = async {
                request(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({})));
                reject_and_await_retry(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({"height": 40})));
                reject_and_await_retry(&mut requests, "/query", Some(40))
                    .await
                    .reply(Json(page));
                reject_and_await_retry(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({"height": 42})));
                request(&mut requests, "/query", Some(42)).await
            };

            let pending = tokio::time::timeout(Duration::from_secs(10), drive)
                .await
                .unwrap();

            match rx.try_recv().unwrap() {
                HyperSyncMessage::Block {
                    block: None,
                    repeated,
                    next_block: Some(40),
                    ..
                } => assert!(repeated.is_empty()),
                event => panic!("unexpected blockchain message: {event:?}"),
            }

            match rx.try_recv().unwrap() {
                HyperSyncMessage::Block {
                    block: Some(block),
                    repeated,
                    next_block: Some(42),
                    ..
                } => {
                    assert_eq!(block.number, 40);
                    assert!(repeated.is_empty());
                }
                event => panic!("unexpected blockchain message: {event:?}"),
            }

            assert!(matches!(
                rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));

            cancel.cancel();
            tokio::time::timeout(Duration::from_secs(2), stream)
                .await
                .unwrap()
                .unwrap();
            assert!(requests.try_recv().is_err());
            drop(pending);
            server.abort();
            clock.abort();
        }

        #[rstest]
        #[tokio::test(start_paused = true)]
        async fn dex_event_stream_resolves_and_keeps_start_height_after_failures() {
            let clock = spawn_virtual_clock();
            let (url, mut requests, server) = start_loopback_server().await;
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let client = Arc::new(json_client_with_retries(&url.parse().unwrap(), 1));
            let cancel = tokio_util::sync::CancellationToken::new();
            let (_, signature, pool) = fee_protocol_page();

            let stream = tokio::spawn(HyperSyncClient::run_dex_event_stream(
                client,
                HyperSyncSender::Blockchain(tx),
                DexEventStreamFilter::new(vec![(signature, vec![pool])]),
                get_dex_extended(Blockchain::Arbitrum, &DEX).unwrap(),
                Arc::new(AtomicU64::new(DEX_CURSOR_UNRESOLVED)),
                None,
                cancel.clone(),
            ));

            let drive = async {
                request(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({"height": null})));
                reject_and_await_retry(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({"height": 0})));
                request(&mut requests, "/query", Some(0))
                    .await
                    .reply(StatusCode::BAD_REQUEST);
                request(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({"height": 45})));
                request(&mut requests, "/query", Some(0)).await
            };

            let pending = tokio::time::timeout(Duration::from_secs(10), drive)
                .await
                .unwrap();

            cancel.cancel();
            tokio::time::timeout(Duration::from_secs(2), stream)
                .await
                .unwrap()
                .unwrap();
            assert!(requests.try_recv().is_err());
            drop(pending);
            server.abort();
            clock.abort();
        }

        // The client spawns stream tasks on the shared live runtime, so this test runs in real time
        #[rstest]
        #[tokio::test]
        async fn update_dex_event_stream_starts_in_task_and_resumes_cursor_on_refresh() {
            let (url, mut requests, server) = start_loopback_server().await;
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

            let mut client = HyperSyncClient {
                chain: Arc::new(Chain::new(Blockchain::Arbitrum, 42161)),
                client: Arc::new(json_client_with_retries(&url.parse().unwrap(), 1)),
                blocks_task: TaskSlot::new(),
                blocks_cancellation_token: None,
                dex_event_tasks: AHashMap::new(),
                tx: Some(HyperSyncSender::Blockchain(tx)),
                pool_addresses: AHashMap::new(),
                cancellation_token: tokio_util::sync::CancellationToken::new(),
            };

            let (page, signature, pool) = fee_protocol_page();

            // The call must return before HyperSync answers, so a HyperSync outage cannot block
            // the data client's command loop.
            tokio::time::timeout(
                Duration::from_secs(10),
                client.update_dex_event_stream(DEX, vec![(signature.clone(), vec![pool])]),
            )
            .await
            .unwrap();

            let drive = async {
                request(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({"height": 40})));
                request(&mut requests, "/query", Some(40))
                    .await
                    .reply(Json(page));
                request(&mut requests, "/query", Some(41)).await
            };

            let replaced = tokio::time::timeout(Duration::from_secs(10), drive)
                .await
                .unwrap();

            // A filter refresh resumes at the saved cursor even when the indexed height is newer
            tokio::time::timeout(
                Duration::from_secs(10),
                client.update_dex_event_stream(
                    DEX,
                    vec![(signature, vec![pool, Address::repeat_byte(0x22)])],
                ),
            )
            .await
            .unwrap();

            let drive = async {
                request(&mut requests, "/height", None)
                    .await
                    .reply(Json(json!({"height": 45})));
                request(&mut requests, "/query", Some(41)).await
            };

            let pending = tokio::time::timeout(Duration::from_secs(10), drive)
                .await
                .unwrap();

            client.disconnect().await;
            assert!(client.dex_event_tasks.is_empty());
            assert!(requests.try_recv().is_err());
            drop((replaced, pending));
            server.abort();
        }

        // Short virtual ticks give loopback I/O time to run before the next deadline
        fn spawn_virtual_clock() -> tokio::task::JoinHandle<()> {
            tokio::spawn(async {
                let mut ticks = tokio::time::interval(Duration::from_millis(1));
                loop {
                    ticks.tick().await;
                }
            })
        }

        async fn start_loopback_server() -> (
            String,
            tokio::sync::mpsc::UnboundedReceiver<LoopbackRequest>,
            tokio::task::JoinHandle<()>,
        ) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let (requests_tx, requests) = tokio::sync::mpsc::unbounded_channel();
            let app = Router::new()
                .fallback(record_request)
                .with_state(requests_tx);

            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (url, requests, server)
        }

        // Returns a query page at block 40 with one PancakeSwap V3 fee-protocol log, its event
        // signature, and its pool address.
        fn fee_protocol_page() -> (Value, String, Address) {
            let mut log: Value = serde_json::from_str(include_str!(
                "../../test_data/pancakeswap_v3_set_fee_protocol_hypersync.json"
            ))
            .unwrap();
            let topics = log.as_object_mut().unwrap().remove("topics").unwrap();
            let signature = topics[0].as_str().unwrap().to_owned();
            let pool = log["address"].as_str().unwrap().parse::<Address>().unwrap();
            log["block_number"] = json!(40);
            log["topic0"] = json!(signature);
            let mut page: Value =
                serde_json::from_str(include_str!("../../test_data/hypersync/query_page.json"))
                    .unwrap();
            page["data"][0]["logs"] = json!([log]);
            (page, signature, pool)
        }

        struct LoopbackRequest {
            path: String,
            body: Value,
            at: Instant,
            response: oneshot::Sender<Response>,
        }

        impl LoopbackRequest {
            fn reply(self, response: impl IntoResponse) {
                self.response.send(response.into_response()).unwrap();
            }

            async fn reply_rate_limit(self, reset: &'static str) -> Instant {
                let (started, observed) = oneshot::channel();
                assert!(RETRY_STARTED.replace(Some(started)).is_none());
                self.reply((
                    StatusCode::TOO_MANY_REQUESTS,
                    [("x-ratelimit-reset", reset)],
                ));

                // The current-thread runtime polls the retry wait before resuming this test
                observed.await.unwrap()
            }
        }

        async fn record_request(
            State(requests): State<tokio::sync::mpsc::UnboundedSender<LoopbackRequest>>,
            request: Request,
        ) -> Response {
            assert_eq!(
                request.headers()["authorization"],
                format!("Bearer {TOKEN}")
            );
            let path = request.uri().path().to_owned();
            let bytes = to_bytes(request.into_body(), 16_384).await.unwrap();
            let body = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap()
            };

            let (response, result) = oneshot::channel();
            requests
                .send(LoopbackRequest {
                    path,
                    body,
                    at: Instant::now(),
                    response,
                })
                .unwrap();

            result
                .await
                .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())
        }

        async fn request(
            requests: &mut tokio::sync::mpsc::UnboundedReceiver<LoopbackRequest>,
            path: &str,
            from_block: Option<u64>,
        ) -> LoopbackRequest {
            let request = requests.recv().await.unwrap();
            assert_eq!(request.path, path);
            assert_eq!(
                request.body.get("from_block").and_then(Value::as_u64),
                from_block
            );
            assert!(request.body.get("to_block").is_none());
            request
        }

        // Rejects the next request with HTTP 400 and returns its retry, which must wait at least
        // the stream retry delay.
        async fn reject_and_await_retry(
            requests: &mut tokio::sync::mpsc::UnboundedReceiver<LoopbackRequest>,
            path: &str,
            from_block: Option<u64>,
        ) -> LoopbackRequest {
            let rejected = request(requests, path, from_block).await;
            let rejected_at = rejected.at;
            rejected.reply(StatusCode::BAD_REQUEST);

            let retried = request(requests, path, from_block).await;
            assert!(retried.at.duration_since(rejected_at) >= STREAM_RETRY_DELAY);
            retried
        }
    }
}
