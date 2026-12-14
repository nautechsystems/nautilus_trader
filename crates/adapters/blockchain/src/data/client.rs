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

use std::{collections::VecDeque, sync::Arc, time::Duration};

use alloy::primitives::B256;
use anyhow::Context;
use nautilus_common::{
    clients::DataClient,
    defi::RequestPoolSnapshot,
    messages::{
        DataEvent,
        defi::{
            DefiDataCommand, DefiRequestCommand, DefiSubscribeCommand, DefiUnsubscribeCommand,
            PoolSnapshotResponse, SubscribeBlocks, SubscribePool, SubscribePoolFeeCollects,
            SubscribePoolFlashEvents, SubscribePoolLiquidityUpdates, SubscribePoolSwaps,
            UnsubscribeBlocks, UnsubscribePool, UnsubscribePoolFeeCollects,
            UnsubscribePoolFlashEvents, UnsubscribePoolLiquidityUpdates, UnsubscribePoolSwaps,
        },
    },
};
use nautilus_live::{
    SocketControlFactory,
    task::{TaskGroup, TaskGroupGuard},
};
use nautilus_model::{
    defi::{DefiData, DexType, PoolIdentifier, SharedChain, validation::validate_address},
    identifiers::{ClientId, Venue},
};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use crate::{
    cache::BlockchainCache,
    config::BlockchainDataClientConfig,
    data::{
        block_hash_matches,
        core::BlockchainDataClientCore,
        subscription::{BlockFeedBackend, BlockFeedOwner},
    },
    exchanges::get_dex_extended,
    hypersync::client::HyperSyncMessage,
    rpc::{
        BlockchainRpcClient,
        core::RpcStreamUpdate,
        error::BlockchainRpcClientError,
        types::{BlockchainMessage, RpcEventType},
    },
};

const MAX_PENDING_POOL_MESSAGES: usize = 10_000;

/// A client for interacting with blockchain data from multiple sources.
///
/// The `BlockchainDataClient` serves as a facade that coordinates between different blockchain
/// data providers, caching mechanisms, and contract interactions. It provides a unified interface
/// for retrieving and processing blockchain data, particularly focused on DeFi protocols.
///
/// This client supports two primary data sources:
/// 1. Direct RPC connections to blockchain nodes (via WebSocket).
/// 2. HyperSync API for efficient historical data queries.
#[derive(Debug)]
pub struct BlockchainDataClient {
    /// The client ID used to identify this client with the data engine.
    pub client_id: ClientId,
    /// The blockchain being targeted by this client instance.
    pub chain: SharedChain,
    /// Configuration parameters for the blockchain data client.
    pub config: BlockchainDataClientConfig,
    /// The core client instance that handles blockchain operations.
    /// Wrapped in Option to allow moving it into the background processing task.
    pub core_client: Option<BlockchainDataClientCore>,
    socket_factory: SocketControlFactory,
    hypersync_rx: Option<tokio::sync::mpsc::UnboundedReceiver<HyperSyncMessage>>,
    hypersync_tx: Option<tokio::sync::mpsc::UnboundedSender<HyperSyncMessage>>,
    command_tx: tokio::sync::mpsc::UnboundedSender<DefiDataCommand>,
    command_rx: Option<tokio::sync::mpsc::UnboundedReceiver<DefiDataCommand>>,
    session_tasks: TaskGroup,
    cancellation_token: tokio_util::sync::CancellationToken,
}

impl BlockchainDataClient {
    /// Creates a new [`BlockchainDataClient`] instance for the specified configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if DEX selections contain duplicates.
    pub fn new(client_id: ClientId, config: BlockchainDataClientConfig) -> anyhow::Result<Self> {
        config.validate()?;

        let chain = Arc::clone(&config.chain);
        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (hypersync_tx, hypersync_rx) = tokio::sync::mpsc::unbounded_channel();
        let socket_factory = SocketControlFactory::new(client_id, None);
        let session_tasks = TaskGroup::new();
        Ok(Self {
            client_id,
            chain,
            core_client: None,
            socket_factory,
            config,
            hypersync_rx: Some(hypersync_rx),
            hypersync_tx: Some(hypersync_tx),
            command_tx,
            command_rx: Some(command_rx),
            cancellation_token: session_tasks.cancellation_token(),
            session_tasks,
        })
    }

    /// Spawns the main processing task that handles commands and blockchain data.
    ///
    /// This method creates a background task that:
    /// 1. Processes subscription/unsubscription commands from the command channel
    /// 2. Handles incoming blockchain data from HyperSync
    /// 3. Processes RPC messages if RPC client is configured
    /// 4. Routes processed data to subscribers
    fn spawn_process_task(
        &mut self,
    ) -> anyhow::Result<tokio::sync::oneshot::Receiver<anyhow::Result<()>>> {
        anyhow::ensure!(self.command_rx.is_some(), "Command receiver already taken");

        let cancellation_token = self.cancellation_token.clone();

        let data_tx = nautilus_common::live::runner::get_data_event_sender();

        let mut core_client = BlockchainDataClientCore::new(
            self.config.clone(),
            None,
            Some(data_tx),
            cancellation_token.clone(),
        )?;
        let command_rx = self
            .command_rx
            .take()
            .expect("command receiver was checked");
        let hypersync_rx = self
            .hypersync_rx
            .take()
            .expect("HyperSync receiver is available before startup");
        let hypersync_tx = self
            .hypersync_tx
            .take()
            .expect("HyperSync sender is available before startup");
        core_client.hypersync_client.set_live_sender(hypersync_tx);
        core_client.set_socket_control(self.socket_factory.control("blockchain-rpc"));

        let (startup_tx, startup_rx) = tokio::sync::oneshot::channel();
        let future = async move {
            log::debug!("Started task 'process'");

            if let Err(e) = core_client.connect().await {
                let _ = startup_tx.send(Err(e));
                return;
            }
            let _ = startup_tx.send(Ok(()));

            Box::pin(Self::process_messages(
                core_client,
                command_rx,
                hypersync_rx,
                cancellation_token,
            ))
            .await;

            log::debug!("Stopped task 'process'");
        };

        self.session_tasks
            .spawn(future)
            .map_err(|e| anyhow::anyhow!("Failed to register blockchain process task: {e}"))?;
        Ok(startup_rx)
    }

    async fn process_messages(
        mut core_client: BlockchainDataClientCore,
        mut command_rx: tokio::sync::mpsc::UnboundedReceiver<DefiDataCommand>,
        mut hypersync_rx: tokio::sync::mpsc::UnboundedReceiver<HyperSyncMessage>,
        cancellation_token: CancellationToken,
    ) {
        let mut pending_pool_messages = VecDeque::new();
        let mut hypersync_next_block = 0;

        loop {
            let hypersync = core_client.rpc_client.is_none()
                || core_client.hypersync_client.blocks_subscription().is_some();
            let next_block = hypersync.then_some(hypersync_next_block);

            tokio::select! {
                () = cancellation_token.cancelled() => {
                    log::debug!("Received cancellation signal in Blockchain data client process task");
                    core_client.disconnect().await;
                    break;
                }
                command = command_rx.recv() => {
                    if let Some(cmd) = command {
                        match cmd {
                            DefiDataCommand::Subscribe(cmd) => {
                                let chain = cmd.blockchain();
                                if chain != core_client.chain.name {
                                    log::error!("Incorrect blockchain for subscribe command: {chain}");
                                    continue;
                                }

                                if let Err(e) = Self::handle_subscribe_command(cmd, &mut core_client).await {
                                    log::error!("Error processing subscribe command: {e}");
                                }
                            }
                            DefiDataCommand::Unsubscribe(cmd) => {
                                let chain = cmd.blockchain();
                                if chain != core_client.chain.name {
                                    log::error!("Incorrect blockchain for subscribe command: {chain}");
                                    continue;
                                }

                                if let Err(e) = Self::handle_unsubscribe_command(cmd, &mut core_client).await {
                                    log::error!("Error processing subscribe command: {e}");
                                }

                                if next_block.is_some()
                                    && core_client.hypersync_client.blocks_subscription().is_none()
                                {
                                    pending_pool_messages.clear();
                                    hypersync_next_block = 0;
                                }
                            }
                            DefiDataCommand::Request(cmd) => {
                                if let Err(e) = Self::handle_request_command(cmd, &mut core_client).await {
                                    log::error!("Error processing request command: {e}");
                                }
                            }
                        }
                    } else {
                        log::debug!("Command channel closed");
                        break;
                    }
                }
                data = hypersync_rx.recv() => {
                    match data {
                        Some(HyperSyncMessage::Data { message, subscription }) => {
                            if !subscription.is_cancelled() {
                                Self::process_live_blockchain_message(
                                    message, &mut core_client, &mut pending_pool_messages, next_block,
                                ).await;
                            }
                        }
                        Some(HyperSyncMessage::Block { block, repeated, next_block: progress, subscription }) => {
                            if subscription.is_cancelled() {
                                continue;
                            }

                            for block in block.into_iter().chain(repeated) {
                                let msg = BlockchainMessage::Block(block);
                                Self::process_live_blockchain_message(
                                    msg, &mut core_client, &mut pending_pool_messages, next_block,
                                ).await;
                            }
                            // Resolve pending events before another receive can evict them
                            if let Some(progress) = progress
                                && next_block.is_some_and(|previous| progress > previous)
                            {
                                hypersync_next_block = progress;
                                Self::publish_pending_pool_messages(
                                    &mut core_client, &mut pending_pool_messages, Some(progress),
                                ).await;
                            }
                        }
                        None => {
                            log::debug!("HyperSync data channel closed");
                            break;
                        }
                    }
                }
                msg = async {
                    match core_client.rpc_client {
                        Some(ref mut rpc_client) => rpc_client.next_rpc_update().await,
                        None => std::future::pending().await,  // Never resolves
                    }
                } => {
                    match msg {
                        Ok(RpcStreamUpdate::Message(msg)) => {
                            Self::process_live_blockchain_message(
                                msg,
                                &mut core_client,
                                &mut pending_pool_messages,
                                next_block,
                            )
                            .await;
                        }
                        Ok(RpcStreamUpdate::Reconnected { block_confirmed }) => {
                            if !block_confirmed {
                                core_client.subscription_manager.block_feed_reconnecting();
                            }
                        }
                        Ok(RpcStreamUpdate::BlockSubscriptionConfirmed) => {
                            core_client.subscription_manager.block_feed_started(BlockFeedBackend::Rpc);
                            log::debug!("Subscribed to blocks via RPC");
                        }
                        Ok(RpcStreamUpdate::BlockSubscriptionFailed(error)) => {
                            if let Err(e) = Self::handle_rpc_block_feed_failure(&mut core_client, error).await {
                                log::error!("Error establishing RPC block feed: {e}");
                            }
                        }
                        Ok(RpcStreamUpdate::PoolSubscriptionFailed(error)) => {
                            log::error!("Error establishing RPC pool feed: {error}");
                        }
                        Err(e) => {
                            log::error!("Error processing RPC message: {e}");
                        }
                    }
                }
            }
        }
    }

    async fn process_live_blockchain_message(
        msg: BlockchainMessage,
        core_client: &mut BlockchainDataClientCore,
        pending_pool_messages: &mut VecDeque<BlockchainMessage>,
        next_block: Option<u64>,
    ) {
        let is_block = matches!(&msg, BlockchainMessage::Block(_));

        let Some(msg) = Self::ready_live_blockchain_message(
            msg,
            &core_client.cache,
            pending_pool_messages,
            next_block,
        ) else {
            return;
        };

        if let Some(data) = Self::data_event_from_blockchain_message(msg, core_client).await {
            core_client.send_data(data);
        }

        if is_block && next_block.is_none() {
            Self::publish_pending_pool_messages(core_client, pending_pool_messages, next_block)
                .await;
        }
    }

    async fn publish_pending_pool_messages(
        core_client: &mut BlockchainDataClientCore,
        pending_pool_messages: &mut VecDeque<BlockchainMessage>,
        next_block: Option<u64>,
    ) {
        let ready_messages = Self::drain_pending_pool_messages(
            pending_pool_messages,
            &core_client.cache,
            next_block,
        );

        for msg in ready_messages {
            if let Some(data) = Self::data_event_from_blockchain_message(msg, core_client).await {
                core_client.send_data(data);
            }
        }
    }

    fn drain_pending_pool_messages(
        pending_pool_messages: &mut VecDeque<BlockchainMessage>,
        cache: &BlockchainCache,
        next_block: Option<u64>,
    ) -> Vec<BlockchainMessage> {
        let pending_count = pending_pool_messages.len();
        let mut ready_messages = Vec::new();

        for _ in 0..pending_count {
            let Some(msg) = pending_pool_messages.pop_front() else {
                break;
            };

            match Self::pool_event_metadata(&msg, cache, next_block) {
                PoolEventMetadata::Ready => ready_messages.push(msg),
                PoolEventMetadata::Pending => pending_pool_messages.push_back(msg),
                PoolEventMetadata::Unavailable => {}
            }
        }

        ready_messages
    }

    fn queue_pending_pool_message(
        pending_pool_messages: &mut VecDeque<BlockchainMessage>,
        msg: BlockchainMessage,
        cache: &BlockchainCache,
        hypersync: bool,
    ) -> Option<BlockchainMessage> {
        let oldest = if pending_pool_messages.len() >= MAX_PENDING_POOL_MESSAGES {
            pending_pool_messages.pop_front()
        } else {
            None
        };

        pending_pool_messages.push_back(msg);

        let oldest = oldest?;
        let block_number = Self::pool_event_block_number(&oldest)?;
        // At capacity only the head can be published without overtaking pending events.
        if hypersync && Self::pool_event_has_block_metadata(&oldest, block_number, cache, true) {
            return Some(oldest);
        }

        log::warn!(
            "Dropping oldest live pool event waiting for block {block_number} metadata; pending buffer reached {MAX_PENDING_POOL_MESSAGES} messages"
        );
        None
    }

    fn ready_live_blockchain_message(
        msg: BlockchainMessage,
        cache: &BlockchainCache,
        pending_pool_messages: &mut VecDeque<BlockchainMessage>,
        next_block: Option<u64>,
    ) -> Option<BlockchainMessage> {
        if let BlockchainMessage::PoolLogRemoved {
            pool_identifier,
            transaction_hash,
            log_index,
        } = &msg
        {
            Self::purge_pending_pool_messages(
                pending_pool_messages,
                pool_identifier,
                transaction_hash,
                *log_index,
            );
            return None;
        }

        match Self::pool_event_metadata(&msg, cache, next_block) {
            PoolEventMetadata::Ready => Some(msg),
            PoolEventMetadata::Pending => Self::queue_pending_pool_message(
                pending_pool_messages,
                msg,
                cache,
                next_block.is_some(),
            ),
            PoolEventMetadata::Unavailable => None,
        }
    }

    fn pool_event_metadata(
        msg: &BlockchainMessage,
        cache: &BlockchainCache,
        next_block: Option<u64>,
    ) -> PoolEventMetadata {
        let Some(block_number) = Self::pool_event_block_number(msg) else {
            return PoolEventMetadata::Ready;
        };

        // Wait for confirmed HyperSync progress so skipped blocks resolve before later pool events
        if next_block.is_some_and(|next_block| block_number >= next_block) {
            return PoolEventMetadata::Pending;
        }

        if Self::pool_event_has_block_metadata(msg, block_number, cache, next_block.is_some()) {
            return PoolEventMetadata::Ready;
        }

        if next_block.is_none() {
            return PoolEventMetadata::Pending;
        }

        log::warn!(
            "Dropping live pool event, matching metadata unavailable for block {block_number}"
        );
        PoolEventMetadata::Unavailable
    }

    fn purge_pending_pool_messages(
        pending_pool_messages: &mut VecDeque<BlockchainMessage>,
        pool_identifier: &PoolIdentifier,
        transaction_hash: &str,
        log_index: u32,
    ) {
        pending_pool_messages.retain(|msg| {
            let is_match = Self::pool_event_identity(msg).is_some_and(
                |(pending_pool_identifier, pending_transaction_hash, pending_log_index)| {
                    pending_pool_identifier == pool_identifier
                        && pending_transaction_hash.eq_ignore_ascii_case(transaction_hash)
                        && pending_log_index == log_index
                },
            );

            !is_match
        });
    }

    fn pool_event_identity(msg: &BlockchainMessage) -> Option<(&PoolIdentifier, &str, u32)> {
        match msg {
            BlockchainMessage::SwapEvent(event) => Some((
                &event.pool_identifier,
                event.transaction_hash.as_str(),
                event.log_index,
            )),
            BlockchainMessage::MintEvent(event) => Some((
                &event.pool_identifier,
                event.transaction_hash.as_str(),
                event.log_index,
            )),
            BlockchainMessage::BurnEvent(event) => Some((
                &event.pool_identifier,
                event.transaction_hash.as_str(),
                event.log_index,
            )),
            BlockchainMessage::CollectEvent(event) => Some((
                &event.pool_identifier,
                event.transaction_hash.as_str(),
                event.log_index,
            )),
            BlockchainMessage::FlashEvent(event) => Some((
                &event.pool_identifier,
                event.transaction_hash.as_str(),
                event.log_index,
            )),
            BlockchainMessage::FeeProtocolUpdateEvent(event) => Some((
                &event.pool_identifier,
                event.transaction_hash.as_str(),
                event.log_index,
            )),
            BlockchainMessage::FeeProtocolCollectEvent(event) => Some((
                &event.pool_identifier,
                event.transaction_hash.as_str(),
                event.log_index,
            )),
            BlockchainMessage::Block(_) | BlockchainMessage::PoolLogRemoved { .. } => None,
        }
    }

    fn pool_event_has_block_metadata(
        msg: &BlockchainMessage,
        block_number: u64,
        cache: &BlockchainCache,
        require_observed_hash: bool,
    ) -> bool {
        let observed_hash = Self::pool_event_block_hash(msg);
        if require_observed_hash && observed_hash.is_none() {
            return false;
        }

        let hash_matches = cache
            .get_block_hash(block_number)
            .is_some_and(|cached| block_hash_matches(observed_hash, cached));
        hash_matches && cache.get_block_timestamp(block_number).is_some()
    }

    fn pool_event_block_number(msg: &BlockchainMessage) -> Option<u64> {
        match msg {
            BlockchainMessage::SwapEvent(event) => Some(event.block_number),
            BlockchainMessage::MintEvent(event) => Some(event.block_number),
            BlockchainMessage::BurnEvent(event) => Some(event.block_number),
            BlockchainMessage::CollectEvent(event) => Some(event.block_number),
            BlockchainMessage::FlashEvent(event) => Some(event.block_number),
            BlockchainMessage::FeeProtocolUpdateEvent(event) => Some(event.block_number),
            BlockchainMessage::FeeProtocolCollectEvent(event) => Some(event.block_number),
            BlockchainMessage::Block(_) | BlockchainMessage::PoolLogRemoved { .. } => None,
        }
    }

    fn pool_event_block_hash(msg: &BlockchainMessage) -> Option<B256> {
        match msg {
            BlockchainMessage::SwapEvent(event) => event.block_hash,
            BlockchainMessage::MintEvent(event) => event.block_hash,
            BlockchainMessage::BurnEvent(event) => event.block_hash,
            BlockchainMessage::CollectEvent(event) => event.block_hash,
            BlockchainMessage::FlashEvent(event) => event.block_hash,
            BlockchainMessage::FeeProtocolUpdateEvent(event) => event.block_hash,
            BlockchainMessage::FeeProtocolCollectEvent(event) => event.block_hash,
            BlockchainMessage::Block(_) | BlockchainMessage::PoolLogRemoved { .. } => None,
        }
    }

    async fn data_event_from_blockchain_message(
        msg: BlockchainMessage,
        core_client: &mut BlockchainDataClientCore,
    ) -> Option<DataEvent> {
        match msg {
            BlockchainMessage::Block(block) => {
                if let Err(e) = core_client.cache.add_block(block.clone()).await {
                    log::error!("Failed to cache block {}: {e}", block.number);
                }

                Some(DataEvent::DeFi(DefiData::Block(block)))
            }
            BlockchainMessage::PoolLogRemoved { .. } => None,
            BlockchainMessage::SwapEvent(swap_event) => {
                match core_client.get_pool(&swap_event.pool_identifier) {
                    Ok(pool) => match core_client.process_pool_swap_event(&swap_event, pool) {
                        Ok(swap) => Some(DataEvent::DeFi(DefiData::PoolSwap(swap))),
                        Err(e) => {
                            log::error!("Error processing pool swap event: {e}");
                            None
                        }
                    },
                    Err(e) => {
                        log::error!(
                            "Failed to get pool {} with error {:?}",
                            swap_event.pool_identifier,
                            e
                        );
                        None
                    }
                }
            }
            BlockchainMessage::BurnEvent(burn_event) => {
                match core_client.get_pool(&burn_event.pool_identifier) {
                    Ok(pool) => {
                        let dex_extended = get_dex_extended(core_client.chain.name, &pool.dex.name)
                            .expect("Failed to get dex extended");

                        match core_client.process_pool_burn_event(&burn_event, pool, dex_extended) {
                            Ok(update) => {
                                Some(DataEvent::DeFi(DefiData::PoolLiquidityUpdate(update)))
                            }
                            Err(e) => {
                                log::error!("Error processing pool burn event: {e}");
                                None
                            }
                        }
                    }
                    Err(e) => {
                        log::error!(
                            "Failed to get pool {} with error {:?}",
                            burn_event.pool_identifier,
                            e
                        );
                        None
                    }
                }
            }
            BlockchainMessage::MintEvent(mint_event) => {
                match core_client.get_pool(&mint_event.pool_identifier) {
                    Ok(pool) => {
                        let dex_extended = get_dex_extended(core_client.chain.name, &pool.dex.name)
                            .expect("Failed to get dex extended");

                        match core_client.process_pool_mint_event(&mint_event, pool, dex_extended) {
                            Ok(update) => {
                                Some(DataEvent::DeFi(DefiData::PoolLiquidityUpdate(update)))
                            }
                            Err(e) => {
                                log::error!("Error processing pool mint event: {e}");
                                None
                            }
                        }
                    }
                    Err(e) => {
                        log::error!(
                            "Failed to get pool {} with error {:?}",
                            mint_event.pool_identifier,
                            e
                        );
                        None
                    }
                }
            }
            BlockchainMessage::CollectEvent(collect_event) => {
                match core_client.get_pool(&collect_event.pool_identifier) {
                    Ok(pool) => {
                        let dex_extended = get_dex_extended(core_client.chain.name, &pool.dex.name)
                            .expect("Failed to get dex extended");

                        match core_client.process_pool_collect_event(
                            &collect_event,
                            pool,
                            dex_extended,
                        ) {
                            Ok(update) => Some(DataEvent::DeFi(DefiData::PoolFeeCollect(update))),
                            Err(e) => {
                                log::error!("Error processing pool collect event: {e}");
                                None
                            }
                        }
                    }
                    Err(e) => {
                        log::error!(
                            "Failed to get pool {} with error {:?}",
                            collect_event.pool_identifier,
                            e
                        );
                        None
                    }
                }
            }
            BlockchainMessage::FlashEvent(flash_event) => {
                match core_client.get_pool(&flash_event.pool_identifier) {
                    Ok(pool) => match core_client.process_pool_flash_event(&flash_event, pool) {
                        Ok(flash) => Some(DataEvent::DeFi(DefiData::PoolFlash(flash))),
                        Err(e) => {
                            log::error!("Error processing pool flash event: {e}");
                            None
                        }
                    },
                    Err(e) => {
                        log::error!(
                            "Failed to get pool {} with error {:?}",
                            flash_event.pool_identifier,
                            e
                        );
                        None
                    }
                }
            }
            BlockchainMessage::FeeProtocolUpdateEvent(update_event) => {
                match core_client.get_pool(&update_event.pool_identifier) {
                    Ok(pool) => match core_client
                        .process_pool_fee_protocol_update_event(&update_event, pool)
                    {
                        Ok(update) => {
                            Some(DataEvent::DeFi(DefiData::PoolFeeProtocolUpdate(update)))
                        }
                        Err(e) => {
                            log::error!("Error processing pool fee-protocol update event: {e}");
                            None
                        }
                    },
                    Err(e) => {
                        log::error!(
                            "Failed to get pool {} with error {:?}",
                            update_event.pool_identifier,
                            e
                        );
                        None
                    }
                }
            }
            BlockchainMessage::FeeProtocolCollectEvent(collect_event) => {
                match core_client.get_pool(&collect_event.pool_identifier) {
                    Ok(pool) => match core_client
                        .process_pool_fee_protocol_collect_event(&collect_event, pool)
                    {
                        Ok(collect) => {
                            Some(DataEvent::DeFi(DefiData::PoolFeeProtocolCollect(collect)))
                        }
                        Err(e) => {
                            log::error!("Error processing pool fee-protocol collect event: {e}");
                            None
                        }
                    },
                    Err(e) => {
                        log::error!(
                            "Failed to get pool {} with error {:?}",
                            collect_event.pool_identifier,
                            e
                        );
                        None
                    }
                }
            }
        }
    }

    /// Processes DeFi subscription commands to start receiving specific blockchain data.
    async fn handle_subscribe_command(
        command: DefiSubscribeCommand,
        core_client: &mut BlockchainDataClientCore,
    ) -> anyhow::Result<()> {
        match command {
            DefiSubscribeCommand::Blocks(_cmd) => {
                log::debug!("Processing subscribe blocks command");

                Self::subscribe_block_feed(core_client, BlockFeedOwner::Explicit).await?;

                Ok(())
            }
            DefiSubscribeCommand::Pool(cmd) => {
                log::debug!(
                    "Processing subscribe pool command for {}",
                    cmd.instrument_id
                );

                if let Ok((_, dex)) = cmd.instrument_id.venue.parse_dex() {
                    let pool_address = validate_address(cmd.instrument_id.symbol.as_str())
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "Invalid pool address '{}' failed with error: {:?}",
                                cmd.instrument_id,
                                e
                            )
                        })?;

                    core_client
                        .subscription_manager
                        .subscribe_pool(dex, pool_address);
                    Self::update_rpc_pool_event_subscriptions(core_client, dex).await?;
                    Self::update_hypersync_pool_event_stream(core_client, dex).await?;

                    log::debug!(
                        "Subscribed to all pool events for {} at address {}",
                        cmd.instrument_id,
                        pool_address
                    );
                } else {
                    anyhow::bail!(
                        "Invalid venue {}, expected Blockchain DEX format",
                        cmd.instrument_id.venue
                    )
                }

                Ok(())
            }
            DefiSubscribeCommand::PoolSwaps(cmd) => {
                log::debug!(
                    "Processing subscribe pool swaps command for {}",
                    cmd.instrument_id
                );

                if let Ok((_, dex)) = cmd.instrument_id.venue.parse_dex() {
                    let pool_address = validate_address(cmd.instrument_id.symbol.as_str())
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "Invalid pool swap address '{}' failed with error: {:?}",
                                cmd.instrument_id,
                                e
                            )
                        })?;
                    core_client
                        .subscription_manager
                        .subscribe_swaps(dex, pool_address);
                    Self::update_rpc_pool_event_subscriptions(core_client, dex).await?;
                    Self::update_hypersync_pool_event_stream(core_client, dex).await?;
                } else {
                    anyhow::bail!(
                        "Invalid venue {}, expected Blockchain DEX format",
                        cmd.instrument_id.venue
                    )
                }

                Ok(())
            }
            DefiSubscribeCommand::PoolLiquidityUpdates(cmd) => {
                log::debug!(
                    "Processing subscribe pool liquidity updates command for address: {}",
                    cmd.instrument_id
                );

                if let Ok((_, dex)) = cmd.instrument_id.venue.parse_dex() {
                    let pool_address = validate_address(cmd.instrument_id.symbol.as_str())
                        .map_err(|_| {
                            anyhow::anyhow!("Invalid pool swap address: {}", cmd.instrument_id)
                        })?;
                    core_client
                        .subscription_manager
                        .subscribe_burns(dex, pool_address);
                    core_client
                        .subscription_manager
                        .subscribe_mints(dex, pool_address);
                    Self::update_rpc_pool_event_subscriptions(core_client, dex).await?;
                    Self::update_hypersync_pool_event_stream(core_client, dex).await?;
                } else {
                    anyhow::bail!(
                        "Invalid venue {}, expected Blockchain DEX format",
                        cmd.instrument_id.venue
                    )
                }

                Ok(())
            }
            DefiSubscribeCommand::PoolFeeCollects(cmd) => {
                log::debug!(
                    "Processing subscribe pool fee collects command for address: {}",
                    cmd.instrument_id
                );

                if let Ok((_, dex)) = cmd.instrument_id.venue.parse_dex() {
                    let pool_address = validate_address(cmd.instrument_id.symbol.as_str())
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "Invalid pool fee collect address: {}",
                                cmd.instrument_id
                            )
                        })?;
                    core_client
                        .subscription_manager
                        .subscribe_collects(dex, pool_address);
                    Self::update_rpc_pool_event_subscriptions(core_client, dex).await?;
                    Self::update_hypersync_pool_event_stream(core_client, dex).await?;
                } else {
                    anyhow::bail!(
                        "Invalid venue {}, expected Blockchain DEX format",
                        cmd.instrument_id.venue
                    )
                }

                Ok(())
            }
            DefiSubscribeCommand::PoolFlashEvents(cmd) => {
                log::debug!(
                    "Processing subscribe pool flash command for address: {}",
                    cmd.instrument_id
                );

                if let Ok((_, dex)) = cmd.instrument_id.venue.parse_dex() {
                    let pool_address = validate_address(cmd.instrument_id.symbol.as_str())
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "Invalid pool flash subscribe address: {}",
                                cmd.instrument_id
                            )
                        })?;
                    core_client
                        .subscription_manager
                        .subscribe_flashes(dex, pool_address);
                    Self::update_rpc_pool_event_subscriptions(core_client, dex).await?;
                    Self::update_hypersync_pool_event_stream(core_client, dex).await?;
                } else {
                    anyhow::bail!(
                        "Invalid venue {}, expected Blockchain DEX format",
                        cmd.instrument_id.venue
                    )
                }

                Ok(())
            }
        }
    }

    /// Processes DeFi unsubscription commands to stop receiving specific blockchain data.
    async fn handle_unsubscribe_command(
        command: DefiUnsubscribeCommand,
        core_client: &mut BlockchainDataClientCore,
    ) -> anyhow::Result<()> {
        match command {
            DefiUnsubscribeCommand::Blocks(_cmd) => {
                log::debug!("Processing unsubscribe blocks command");

                Self::unsubscribe_block_feed(core_client, BlockFeedOwner::Explicit).await?;

                Ok(())
            }
            DefiUnsubscribeCommand::Pool(cmd) => {
                log::debug!(
                    "Processing unsubscribe pool command for {}",
                    cmd.instrument_id
                );

                if let Ok((_, dex)) = cmd.instrument_id.venue.parse_dex() {
                    let pool_address = validate_address(cmd.instrument_id.symbol.as_str())
                        .map_err(|_| {
                            anyhow::anyhow!("Invalid pool address: {}", cmd.instrument_id)
                        })?;

                    core_client
                        .subscription_manager
                        .unsubscribe_pool(dex, pool_address);
                    Self::update_rpc_pool_event_subscriptions(core_client, dex).await?;
                    Self::update_hypersync_pool_event_stream(core_client, dex).await?;

                    log::debug!(
                        "Unsubscribed from all pool events for {} at address {}",
                        cmd.instrument_id,
                        pool_address
                    );
                } else {
                    anyhow::bail!(
                        "Invalid venue {}, expected Blockchain DEX format",
                        cmd.instrument_id.venue
                    )
                }

                Ok(())
            }
            DefiUnsubscribeCommand::PoolSwaps(cmd) => {
                log::debug!("Processing unsubscribe pool swaps command");

                if let Ok((_, dex)) = cmd.instrument_id.venue.parse_dex() {
                    let pool_address = validate_address(cmd.instrument_id.symbol.as_str())
                        .map_err(|_| {
                            anyhow::anyhow!("Invalid pool swap address: {}", cmd.instrument_id)
                        })?;
                    core_client
                        .subscription_manager
                        .unsubscribe_swaps(dex, pool_address);
                    Self::update_rpc_pool_event_subscriptions(core_client, dex).await?;
                    Self::update_hypersync_pool_event_stream(core_client, dex).await?;
                } else {
                    anyhow::bail!(
                        "Invalid venue {}, expected Blockchain DEX format",
                        cmd.instrument_id.venue
                    )
                }

                Ok(())
            }
            DefiUnsubscribeCommand::PoolLiquidityUpdates(cmd) => {
                log::debug!(
                    "Processing unsubscribe pool liquidity updates command for {}",
                    cmd.instrument_id
                );

                if let Ok((_, dex)) = cmd.instrument_id.venue.parse_dex() {
                    let pool_address = validate_address(cmd.instrument_id.symbol.as_str())
                        .map_err(|_| {
                            anyhow::anyhow!("Invalid pool swap address: {}", cmd.instrument_id)
                        })?;
                    core_client
                        .subscription_manager
                        .unsubscribe_burns(dex, pool_address);
                    core_client
                        .subscription_manager
                        .unsubscribe_mints(dex, pool_address);
                    Self::update_rpc_pool_event_subscriptions(core_client, dex).await?;
                    Self::update_hypersync_pool_event_stream(core_client, dex).await?;
                } else {
                    anyhow::bail!(
                        "Invalid venue {}, expected Blockchain DEX format",
                        cmd.instrument_id.venue
                    )
                }

                Ok(())
            }
            DefiUnsubscribeCommand::PoolFeeCollects(cmd) => {
                log::debug!(
                    "Processing unsubscribe pool fee collects command for {}",
                    cmd.instrument_id
                );

                if let Ok((_, dex)) = cmd.instrument_id.venue.parse_dex() {
                    let pool_address = validate_address(cmd.instrument_id.symbol.as_str())
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "Invalid pool fee collect address: {}",
                                cmd.instrument_id
                            )
                        })?;
                    core_client
                        .subscription_manager
                        .unsubscribe_collects(dex, pool_address);
                    Self::update_rpc_pool_event_subscriptions(core_client, dex).await?;
                    Self::update_hypersync_pool_event_stream(core_client, dex).await?;
                } else {
                    anyhow::bail!(
                        "Invalid venue {}, expected Blockchain DEX format",
                        cmd.instrument_id.venue
                    )
                }

                Ok(())
            }
            DefiUnsubscribeCommand::PoolFlashEvents(cmd) => {
                log::debug!(
                    "Processing unsubscribe pool flash command for {}",
                    cmd.instrument_id
                );

                if let Ok((_, dex)) = cmd.instrument_id.venue.parse_dex() {
                    let pool_address = validate_address(cmd.instrument_id.symbol.as_str())
                        .map_err(|_| {
                            anyhow::anyhow!("Invalid pool flash address: {}", cmd.instrument_id)
                        })?;
                    core_client
                        .subscription_manager
                        .unsubscribe_flashes(dex, pool_address);
                    Self::update_rpc_pool_event_subscriptions(core_client, dex).await?;
                    Self::update_hypersync_pool_event_stream(core_client, dex).await?;
                } else {
                    anyhow::bail!(
                        "Invalid venue {}, expected Blockchain DEX format",
                        cmd.instrument_id.venue
                    )
                }

                Ok(())
            }
        }
    }

    async fn update_rpc_pool_event_subscriptions(
        core_client: &mut BlockchainDataClientCore,
        dex: DexType,
    ) -> anyhow::Result<()> {
        let updates = vec![
            (
                RpcEventType::PoolSwap(dex),
                core_client
                    .subscription_manager
                    .get_subscribed_pool_swap_addresses(&dex),
                core_client
                    .subscription_manager
                    .get_dex_pool_swap_event_signature(&dex),
            ),
            (
                RpcEventType::PoolMint(dex),
                core_client
                    .subscription_manager
                    .get_subscribed_pool_mint_addresses(&dex),
                core_client
                    .subscription_manager
                    .get_dex_pool_mint_event_signature(&dex),
            ),
            (
                RpcEventType::PoolBurn(dex),
                core_client
                    .subscription_manager
                    .get_subscribed_pool_burn_addresses(&dex),
                core_client
                    .subscription_manager
                    .get_dex_pool_burn_event_signature(&dex),
            ),
            (
                RpcEventType::PoolCollect(dex),
                core_client
                    .subscription_manager
                    .get_subscribed_pool_collect_addresses(&dex),
                core_client
                    .subscription_manager
                    .get_dex_pool_collect_event_signature(&dex),
            ),
            (
                RpcEventType::PoolFlash(dex),
                core_client
                    .subscription_manager
                    .get_subscribed_pool_flash_addresses(&dex),
                core_client
                    .subscription_manager
                    .get_dex_pool_flash_event_signature(&dex),
            ),
            (
                RpcEventType::PoolFeeProtocolUpdate(dex),
                core_client
                    .subscription_manager
                    .get_subscribed_pool_fee_protocol_update_addresses(&dex),
                core_client
                    .subscription_manager
                    .get_dex_pool_fee_protocol_update_event_signature(&dex),
            ),
            (
                RpcEventType::PoolFeeProtocolCollect(dex),
                core_client
                    .subscription_manager
                    .get_subscribed_pool_fee_protocol_collect_addresses(&dex),
                core_client
                    .subscription_manager
                    .get_dex_pool_fee_protocol_collect_event_signature(&dex),
            ),
        ];

        let has_pool_event_subscriptions = Self::has_active_pool_event_subscriptions(core_client);

        if core_client.rpc_client.is_none() {
            return Ok(());
        }

        if has_pool_event_subscriptions {
            Self::subscribe_block_feed(core_client, BlockFeedOwner::PoolEvents).await?;
        }

        let mut failures = Vec::new();

        if let Some(ref mut rpc) = core_client.rpc_client {
            for (event_type, addresses, event_signature) in updates {
                if let Some(event_signature) = event_signature
                    && let Err(e) = rpc
                        .subscribe_pool_events(event_type, &addresses, event_signature)
                        .await
                {
                    failures.push(format!("{event_type:?} ({e})"));
                }
            }
        }

        if !has_pool_event_subscriptions {
            Self::unsubscribe_block_feed(core_client, BlockFeedOwner::PoolEvents).await?;
        }

        if !failures.is_empty() {
            anyhow::bail!(
                "RPC pool subscription updates failed for {}",
                failures.join(", ")
            );
        }

        Ok(())
    }

    async fn update_hypersync_pool_event_stream(
        core_client: &mut BlockchainDataClientCore,
        dex: DexType,
    ) -> anyhow::Result<()> {
        if core_client.rpc_client.is_some() {
            return Ok(());
        }

        let event_filters = core_client
            .subscription_manager
            .get_active_pool_event_filters(&dex);
        let has_pool_event_subscriptions = Self::has_active_pool_event_subscriptions(core_client);

        if has_pool_event_subscriptions {
            Self::subscribe_block_feed(core_client, BlockFeedOwner::PoolEvents).await?;
        }

        core_client
            .hypersync_client
            .update_dex_event_stream(dex, event_filters)
            .await;

        if !has_pool_event_subscriptions {
            Self::unsubscribe_block_feed(core_client, BlockFeedOwner::PoolEvents).await?;
        }

        Ok(())
    }

    fn has_active_pool_event_subscriptions(core_client: &BlockchainDataClientCore) -> bool {
        core_client
            .subscription_manager
            .has_pool_event_subscriptions()
    }

    async fn subscribe_block_feed(
        core_client: &mut BlockchainDataClientCore,
        owner: BlockFeedOwner,
    ) -> anyhow::Result<()> {
        let preferred_backend = if core_client.rpc_client.is_some() {
            BlockFeedBackend::Rpc
        } else {
            BlockFeedBackend::HyperSync
        };
        let Some(backend) = core_client
            .subscription_manager
            .add_block_demand(owner, preferred_backend)
        else {
            return Ok(());
        };

        match backend {
            BlockFeedBackend::Rpc => {
                let Some(rpc) = core_client.rpc_client.as_mut() else {
                    anyhow::bail!("RPC block feed selected without an RPC client")
                };

                if let Err(e) = rpc.subscribe_blocks().await {
                    return Self::handle_rpc_block_feed_failure(core_client, e).await;
                }

                core_client.subscription_manager.block_feed_rpc_pending();
            }
            BlockFeedBackend::HyperSync => Self::start_hypersync_block_feed(core_client).await,
        }

        Ok(())
    }

    async fn handle_rpc_block_feed_failure(
        core_client: &mut BlockchainDataClientCore,
        error: BlockchainRpcClientError,
    ) -> anyhow::Result<()> {
        core_client
            .subscription_manager
            .block_feed_stopped(BlockFeedBackend::Rpc);

        if !core_client.subscription_manager.has_explicit_block_demand() {
            return Err(error.into());
        }

        log::warn!("RPC blocks subscription failed: {error}, falling back to HyperSync");
        Self::start_hypersync_block_feed(core_client).await;
        Ok(())
    }

    async fn start_hypersync_block_feed(core_client: &mut BlockchainDataClientCore) {
        log::debug!("Subscribing to blocks via HyperSync");
        core_client.hypersync_client.subscribe_blocks();
        tokio::task::yield_now().await;
        core_client
            .subscription_manager
            .block_feed_started(BlockFeedBackend::HyperSync);
    }

    async fn unsubscribe_block_feed(
        core_client: &mut BlockchainDataClientCore,
        owner: BlockFeedOwner,
    ) -> anyhow::Result<()> {
        let Some(backend) = core_client.subscription_manager.remove_block_demand(owner) else {
            log::debug!("Keeping block subscription active while another owner remains");
            return Ok(());
        };

        match backend {
            BlockFeedBackend::Rpc => {
                let Some(rpc) = core_client.rpc_client.as_mut() else {
                    anyhow::bail!("RPC block feed active without an RPC client")
                };
                rpc.unsubscribe_blocks().await?;
                log::debug!("Unsubscribed from blocks via RPC");
            }
            BlockFeedBackend::HyperSync => {
                core_client.hypersync_client.unsubscribe_blocks().await;
                log::debug!("Unsubscribed from blocks via HyperSync");
            }
        }

        core_client.subscription_manager.block_feed_stopped(backend);
        Ok(())
    }

    /// Processes DeFi request commands to fetch specific blockchain data.
    async fn handle_request_command(
        command: DefiRequestCommand,
        core_client: &mut BlockchainDataClientCore,
    ) -> anyhow::Result<()> {
        match command {
            DefiRequestCommand::PoolSnapshot(cmd) => {
                log::debug!("Processing pool snapshot request for {}", cmd.instrument_id);

                let pool_address =
                    validate_address(cmd.instrument_id.symbol.as_str()).map_err(|e| {
                        anyhow::anyhow!(
                            "Invalid pool address '{}' failed with error: {:?}",
                            cmd.instrument_id,
                            e
                        )
                    })?;

                let pool_identifier =
                    PoolIdentifier::Address(Ustr::from(&pool_address.to_string()));

                match core_client.get_pool(&pool_identifier) {
                    Ok(pool) => {
                        let pool = Arc::clone(pool);
                        log::debug!("Found pool for snapshot request: {}", cmd.instrument_id);

                        // Send the pool definition
                        let pool_data = DataEvent::DeFi(DefiData::Pool(pool.as_ref().clone()));
                        core_client.send_data(pool_data);

                        match core_client
                            .bootstrap_latest_pool_profiler(&pool, None)
                            .await
                        {
                            Ok((profiler, already_valid)) => match profiler.extract_snapshot() {
                                Ok(snapshot) => {
                                    log::debug!(
                                        "Saving pool snapshot with {} positions and {} ticks to database...",
                                        snapshot.positions.len(),
                                        snapshot.ticks.len()
                                    );
                                    core_client
                                        .cache
                                        .add_pool_snapshot(
                                            &pool.dex.name,
                                            &pool.pool_identifier,
                                            &snapshot,
                                        )
                                        .await?;

                                    // If the snapshot is usable, send it back to the data engine.
                                    if core_client
                                        .check_snapshot_validity(&profiler, already_valid)
                                        .await?
                                        .is_usable()
                                    {
                                        let response =
                                            PoolSnapshotResponse::new(cmd.request_id, snapshot);
                                        core_client
                                            .send_data(DataEvent::PoolSnapshotResponse(response));
                                    }
                                }
                                Err(e) => log::error!(
                                    "Failed to extract snapshot for {}: {e}",
                                    cmd.instrument_id
                                ),
                            },
                            Err(e) => log::error!(
                                "Failed to bootstrap pool profiler for {} and extract snapshot with error {e}",
                                cmd.instrument_id
                            ),
                        }
                    }
                    Err(e) => {
                        log::warn!("Pool {} not found in cache: {e}", cmd.instrument_id);
                    }
                }

                Ok(())
            }
        }
    }

    /// Waits for the background processing task to complete.
    ///
    /// This method blocks until the spawned process task finishes execution,
    /// which typically happens after a shutdown signal is sent.
    ///
    /// # Errors
    ///
    /// Returns an error if bounded task shutdown fails.
    pub async fn await_process_task_close(&self) -> anyhow::Result<()> {
        self.session_tasks
            .finish_shutdown(Duration::from_secs(2), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Blockchain process task shutdown failed: {e}"))?;
        Ok(())
    }

    async fn prepare_task_group(&mut self) -> anyhow::Result<()> {
        if !self.session_tasks.is_open() {
            self.session_tasks.begin_shutdown();
            self.await_process_task_close().await?;
            self.reset_channels();
            self.session_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start blockchain task generation: {e}"))?;
            self.cancellation_token = self.session_tasks.cancellation_token();
        }
        Ok(())
    }

    fn reset_channels(&mut self) {
        let (hypersync_tx, hypersync_rx) = tokio::sync::mpsc::unbounded_channel();
        self.hypersync_tx = Some(hypersync_tx);
        self.hypersync_rx = Some(hypersync_rx);
        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        self.command_tx = command_tx;
        self.command_rx = Some(command_rx);
    }
}

enum PoolEventMetadata {
    Ready,
    Pending,
    Unavailable,
}

#[async_trait::async_trait(?Send)]
impl DataClient for BlockchainDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        // Blockchain data clients don't map to a single venue since they can provide
        // data for multiple DEXs across the blockchain
        None
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Starting blockchain data client: chain_name={}, dex_ids={:?}, use_hypersync_for_live_data={}, proxy_url={:?}",
            self.chain.name,
            self.config.dex_ids,
            self.config.use_hypersync_for_live_data,
            self.config.proxy_url
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Stopping blockchain data client for '{chain_name}'",
            chain_name = self.chain.name
        );
        self.session_tasks.begin_shutdown();
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Resetting blockchain data client for '{chain_name}'",
            chain_name = self.chain.name
        );
        self.session_tasks.begin_shutdown();
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Disposing blockchain data client for '{chain_name}'",
            chain_name = self.chain.name
        );
        self.session_tasks.begin_shutdown();
        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.config.validate()?;

        if self.session_tasks.is_open() && !self.session_tasks.is_empty() {
            return Ok(());
        }

        log::info!(
            "Connecting blockchain data client for '{}'",
            self.chain.name
        );

        self.prepare_task_group().await?;
        let setup_guard = TaskGroupGuard::new(&[&self.session_tasks], || {});
        let startup = self.spawn_process_task()?;
        if let Err(e) = startup
            .await
            .context("Blockchain process task stopped before startup")?
        {
            self.session_tasks.begin_shutdown();
            let teardown_result = self.await_process_task_close().await;
            self.reset_channels();

            if let Err(teardown_error) = teardown_result {
                return Err(e.context(format!(
                    "Blockchain data startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e);
        }

        setup_guard.disarm();
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Disconnecting blockchain data client for '{}'",
            self.chain.name
        );

        self.session_tasks.begin_shutdown();
        let tasks_result = self.await_process_task_close().await;
        self.reset_channels();

        tasks_result
    }

    fn is_connected(&self) -> bool {
        self.session_tasks.is_open()
            && !self.session_tasks.is_empty()
            && !self.session_tasks.all_finished()
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    fn subscribe_blocks(&mut self, cmd: SubscribeBlocks) -> anyhow::Result<()> {
        let command = DefiDataCommand::Subscribe(DefiSubscribeCommand::Blocks(cmd));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn subscribe_pool(&mut self, cmd: SubscribePool) -> anyhow::Result<()> {
        let command = DefiDataCommand::Subscribe(DefiSubscribeCommand::Pool(cmd));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn subscribe_pool_swaps(&mut self, cmd: SubscribePoolSwaps) -> anyhow::Result<()> {
        let command = DefiDataCommand::Subscribe(DefiSubscribeCommand::PoolSwaps(cmd));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn subscribe_pool_liquidity_updates(
        &mut self,
        cmd: SubscribePoolLiquidityUpdates,
    ) -> anyhow::Result<()> {
        let command = DefiDataCommand::Subscribe(DefiSubscribeCommand::PoolLiquidityUpdates(cmd));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn subscribe_pool_fee_collects(&mut self, cmd: SubscribePoolFeeCollects) -> anyhow::Result<()> {
        let command = DefiDataCommand::Subscribe(DefiSubscribeCommand::PoolFeeCollects(cmd));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn subscribe_pool_flash_events(&mut self, cmd: SubscribePoolFlashEvents) -> anyhow::Result<()> {
        let command = DefiDataCommand::Subscribe(DefiSubscribeCommand::PoolFlashEvents(cmd));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn unsubscribe_blocks(&mut self, cmd: &UnsubscribeBlocks) -> anyhow::Result<()> {
        let command = DefiDataCommand::Unsubscribe(DefiUnsubscribeCommand::Blocks(cmd.clone()));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn unsubscribe_pool(&mut self, cmd: &UnsubscribePool) -> anyhow::Result<()> {
        let command = DefiDataCommand::Unsubscribe(DefiUnsubscribeCommand::Pool(cmd.clone()));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn unsubscribe_pool_swaps(&mut self, cmd: &UnsubscribePoolSwaps) -> anyhow::Result<()> {
        let command = DefiDataCommand::Unsubscribe(DefiUnsubscribeCommand::PoolSwaps(cmd.clone()));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn unsubscribe_pool_liquidity_updates(
        &mut self,
        cmd: &UnsubscribePoolLiquidityUpdates,
    ) -> anyhow::Result<()> {
        let command =
            DefiDataCommand::Unsubscribe(DefiUnsubscribeCommand::PoolLiquidityUpdates(cmd.clone()));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn unsubscribe_pool_fee_collects(
        &mut self,
        cmd: &UnsubscribePoolFeeCollects,
    ) -> anyhow::Result<()> {
        let command =
            DefiDataCommand::Unsubscribe(DefiUnsubscribeCommand::PoolFeeCollects(cmd.clone()));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn unsubscribe_pool_flash_events(
        &mut self,
        cmd: &UnsubscribePoolFlashEvents,
    ) -> anyhow::Result<()> {
        let command =
            DefiDataCommand::Unsubscribe(DefiUnsubscribeCommand::PoolFlashEvents(cmd.clone()));
        self.command_tx.send(command)?;
        Ok(())
    }

    fn request_pool_snapshot(&self, cmd: RequestPoolSnapshot) -> anyhow::Result<()> {
        let command = DefiDataCommand::Request(DefiRequestCommand::PoolSnapshot(cmd));
        self.command_tx.send(command)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{str::FromStr, sync::Arc};

    use alloy::primitives::{B256, I256, U160, U256, address};
    #[cfg(not(madsim))]
    use axum::{Router, http::StatusCode, routing::get};
    #[cfg(not(madsim))]
    use nautilus_core::UUID4;
    use nautilus_core::UnixNanos;
    use nautilus_model::defi::{Block, Blockchain, Chain, DexType, Pool, PoolIdentifier, Token};
    use rstest::rstest;
    #[cfg(not(madsim))]
    use uuid::Uuid;

    use super::*;
    #[cfg(not(madsim))]
    use crate::cache::database::tests::disconnected_test_database;
    use crate::events::{
        burn::BurnEvent, collect::CollectEvent, fee_protocol_collect::FeeProtocolCollectEvent,
        fee_protocol_update::FeeProtocolUpdateEvent, flash::FlashEvent, mint::MintEvent,
        swap::SwapEvent,
    };

    const WETH_USDT_CREATION_BLOCK: u64 = 12_375_326;

    #[cfg(not(madsim))]
    #[rstest]
    fn snapshot_height_failure_keeps_processing_live_data() {
        run_live_data_test("snapshot_height_failure_child");
    }

    #[cfg(not(madsim))]
    #[rstest]
    fn full_pending_queue_keeps_event_for_received_block() {
        run_live_data_test("full_pending_queue_child");
    }

    #[cfg(not(madsim))]
    #[rstest]
    fn stopped_block_feed_cannot_release_old_pool_events() {
        run_live_data_test("stopped_block_feed_child");
    }

    #[cfg(not(any(madsim, feature = "turmoil")))]
    #[rstest]
    fn rejected_explicit_block_subscription_starts_hypersync() {
        run_live_data_test("rejected_explicit_block_subscription_child");
    }

    #[cfg(not(madsim))]
    #[rstest]
    fn rpc_pool_update_reports_each_failed_filter() {
        run_live_data_test("rpc_pool_update_reports_each_failed_filter_child");
    }

    #[cfg(not(madsim))]
    fn run_live_data_test(name: &str) {
        let executable = std::env::current_exe().unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let child_test = format!("{module}::{name}");
        let output = std::process::Command::new(executable)
            .args(["--exact", &child_test, "--ignored"])
            .env("ENVIO_API_TOKEN", Uuid::nil().to_string())
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(0), "{stdout}");
        assert!(
            stdout.contains(&format!("test {child_test} ... ok")),
            "{stdout}"
        );
    }

    #[cfg(not(madsim))]
    #[ignore = "runs only in the isolated process with a dummy HyperSync token"]
    #[tokio::test]
    async fn rpc_pool_update_reports_each_failed_filter_child() {
        let mut chain = Chain::from_chain_id(1).unwrap().clone();
        chain.hypersync_url = Some("http://127.0.0.1:1".to_string());
        let config = BlockchainDataClientConfig::builder()
            .chain(Arc::new(chain))
            .http_rpc_url("http://127.0.0.1:1".into())
            .wss_rpc_url("ws://127.0.0.1:1".into())
            .use_hypersync_for_live_data(false)
            .build();
        let mut core =
            BlockchainDataClientCore::new(config, None, None, CancellationToken::new()).unwrap();
        let dex_id = DexType::UniswapV3;
        let dex = get_dex_extended(core.chain.name, &dex_id).unwrap();
        let manager = &mut core.subscription_manager;
        manager.register_dex_for_subscriptions(
            dex_id,
            dex.swap_created_event.as_ref(),
            dex.mint_created_event.as_ref(),
            dex.burn_created_event.as_ref(),
            dex.collect_created_event.as_ref(),
            dex.flash_created_event.as_deref(),
        );
        manager.block_feed_started(BlockFeedBackend::Rpc);
        manager.subscribe_swaps(dex_id, address!("1111111111111111111111111111111111111111"));
        manager.subscribe_flashes(dex_id, address!("2222222222222222222222222222222222222222"));

        let error = BlockchainDataClient::update_rpc_pool_event_subscriptions(&mut core, dex_id)
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "RPC pool subscription updates failed for PoolSwap(UniswapV3) (Client error: Client not connected), PoolFlash(UniswapV3) (Client error: Client not connected)",
        );
    }

    #[cfg(not(any(madsim, feature = "turmoil")))]
    #[ignore = "runs only in the isolated process with a dummy HyperSync token"]
    #[tokio::test]
    async fn rejected_explicit_block_subscription_child() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        let height_requested = Arc::new(tokio::sync::Notify::new());
        let notify = Arc::clone(&height_requested);
        let app = Router::new().route(
            "/height",
            get(move || {
                let notify = Arc::clone(&notify);
                async move {
                    notify.notify_one();
                    StatusCode::BAD_REQUEST
                }
            }),
        );

        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_url = format!("http://{}", http.local_addr().unwrap());

        let http_server = tokio::spawn(async move { axum::serve(http, app).await.unwrap() });

        let pool = weth_usdt_pool();
        let pool_address = pool.pool_identifier.to_address().unwrap();
        let flash_topic =
            alloy::primitives::keccak256(b"Flash(address,address,uint256,uint256,uint256,uint256)");
        let previous_hash = B256::repeat_byte(0x40);
        let pending_hash = B256::repeat_byte(0x42);
        let send_logs = Arc::new(tokio::sync::Notify::new());
        let logs_ready = Arc::clone(&send_logs);

        let ws = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let wss_rpc_url = format!("ws://{}", ws.local_addr().unwrap());
        let cancel = CancellationToken::new();
        let ws_cancel = cancel.clone();

        let ws_server = tokio::spawn(async move {
            let (stream, _) = ws.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let request = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let request: serde_json::Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["method"], "eth_subscribe");
            assert_eq!(
                request["params"],
                serde_json::json!(["logs", {
                    "address": [format!("{pool_address:?}")],
                    "topics": [flash_topic.to_string()],
                }]),
            );
            let ack = serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": "0x1"});
            socket
                .send(Message::Text(ack.to_string().into()))
                .await
                .unwrap();

            let request = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let request: serde_json::Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["method"], "eth_subscribe");
            assert_eq!(request["params"], serde_json::json!(["newHeads"]));
            let rejection = serde_json::json!({
                "jsonrpc": "2.0", "id": request["id"],
                "error": {"code": -32602, "message": "Invalid params"},
            });
            socket
                .send(Message::Text(rejection.to_string().into()))
                .await
                .unwrap();
            logs_ready.notified().await;

            for (block_number, hash, log_index) in [(42, pending_hash, 0), (40, previous_hash, 1)] {
                let log = serde_json::json!({
                    "jsonrpc": "2.0", "method": "eth_subscription",
                    "params": {
                        "subscription": "0x1",
                        "result": {
                            "removed": false,
                            "address": format!("{pool_address:?}"),
                            "blockNumber": format!("0x{block_number:x}"),
                            "blockHash": hash.to_string(),
                            "transactionHash": B256::repeat_byte(0x11).to_string(),
                            "transactionIndex": "0x0",
                            "logIndex": format!("0x{log_index:x}"),
                            "data": format!("0x{}", "00".repeat(128)),
                            "topics": [flash_topic.to_string(), B256::ZERO.to_string(), B256::ZERO.to_string()]
                        }
                    }
                });
                socket
                    .send(Message::Text(log.to_string().into()))
                    .await
                    .unwrap();
            }

            ws_cancel.cancelled().await;
        });

        let mut chain = Chain::from_chain_id(1).unwrap().clone();
        chain.hypersync_url = Some(http_url.clone());
        let config = BlockchainDataClientConfig::builder()
            .chain(Arc::new(chain))
            .http_rpc_url(http_url.into())
            .wss_rpc_url(wss_rpc_url.into())
            .use_hypersync_for_live_data(false)
            .build();
        let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut core =
            BlockchainDataClientCore::new(config, None, Some(data_tx.into()), cancel.clone())
                .unwrap();
        core.cache.add_pool(pool.as_ref().clone()).await.unwrap();
        let block = test_block(42, &pending_hash.to_string(), 42);
        core.cache.cache_block_metadata(&block).unwrap();
        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (hypersync_tx, hypersync_rx) = tokio::sync::mpsc::unbounded_channel();
        core.hypersync_client.set_live_sender(hypersync_tx.clone());
        let rpc = core.rpc_client.as_mut().unwrap();
        rpc.connect().await.unwrap();
        rpc.subscribe_pool_events(
            RpcEventType::PoolFlash(DexType::UniswapV3),
            &[pool_address],
            flash_topic.to_string(),
        )
        .await
        .unwrap();

        let process = tokio::spawn(BlockchainDataClient::process_messages(
            core,
            command_rx,
            hypersync_rx,
            cancel.clone(),
        ));

        let command = SubscribeBlocks::new(
            Blockchain::Ethereum,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        command_tx
            .send(DefiDataCommand::Subscribe(DefiSubscribeCommand::Blocks(
                command,
            )))
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), height_requested.notified())
            .await
            .expect("HyperSync did not start after RPC rejected the block subscription");

        let subscription = cancel.child_token();
        hypersync_tx
            .send(HyperSyncMessage::Block {
                block: Some(test_block(40, &previous_hash.to_string(), 40)),
                repeated: vec![],
                next_block: Some(41),
                subscription: subscription.clone(),
            })
            .unwrap();

        let marker = tokio::time::timeout(Duration::from_secs(5), data_rx.recv())
            .await
            .unwrap();
        assert!(
            matches!(marker, Some(DataEvent::DeFi(DefiData::Block(block))) if block.number == 40)
        );

        send_logs.notify_one();
        let previous = tokio::time::timeout(Duration::from_secs(5), data_rx.recv())
            .await
            .unwrap();
        assert!(matches!(
            previous,
            Some(DataEvent::DeFi(DefiData::PoolFlash(event)))
                if event.block == 40 && event.log_index == 1 && event.ts_event == UnixNanos::from(40)
        ));

        hypersync_tx
            .send(HyperSyncMessage::Block {
                block: None,
                repeated: vec![],
                next_block: Some(43),
                subscription,
            })
            .unwrap();

        let event = tokio::time::timeout(Duration::from_secs(5), data_rx.recv())
            .await
            .unwrap();

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), process)
            .await
            .unwrap()
            .unwrap();
        ws_server.await.unwrap();
        http_server.abort();
        assert!(matches!(
            event,
            Some(DataEvent::DeFi(DefiData::PoolFlash(event)))
                if event.block == 42 && event.log_index == 0 && event.ts_event == UnixNanos::from(42)
        ));
    }

    #[cfg(not(madsim))]
    #[ignore = "runs only in the isolated process with a dummy HyperSync token"]
    #[tokio::test]
    async fn snapshot_height_failure_child() {
        let height_requested = Arc::new(tokio::sync::Notify::new());
        let notify = Arc::clone(&height_requested);
        let app = Router::new().route(
            "/height",
            get(move || {
                let notify = Arc::clone(&notify);
                async move {
                    notify.notify_one();
                    StatusCode::BAD_REQUEST
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut chain = Chain::from_chain_id(1).unwrap().clone();
        chain.hypersync_url = Some(url.clone());
        let config = BlockchainDataClientConfig::builder()
            .chain(Arc::new(chain))
            .http_rpc_url(url.into())
            .use_hypersync_for_live_data(true)
            .build();

        let cancel = CancellationToken::new();
        let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();
        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (hypersync_tx, hypersync_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut core =
            BlockchainDataClientCore::new(config, None, Some(data_tx.into()), cancel.clone())
                .unwrap();
        let pool = weth_usdt_pool();
        core.cache.add_pool(pool.as_ref().clone()).await.unwrap();
        core.cache.database = Some(disconnected_test_database());
        let hash = B256::repeat_byte(0x42);
        let timestamp = UnixNanos::from(1_700_000_000_000_000_000);
        let block = test_block(42, &hash.to_string(), timestamp.as_u64());
        core.cache.cache_block_metadata(&block).unwrap();

        let process = tokio::spawn(BlockchainDataClient::process_messages(
            core,
            command_rx,
            hypersync_rx,
            cancel.clone(),
        ));

        let request = RequestPoolSnapshot::new(
            pool.instrument_id,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        let request = DefiDataCommand::Request(DefiRequestCommand::PoolSnapshot(request));
        command_tx.send(request).unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), data_rx.recv())
            .await
            .unwrap();
        assert!(
            matches!(first, Some(DataEvent::DeFi(DefiData::Pool(definition))) if definition.instrument_id == pool.instrument_id)
        );

        tokio::time::timeout(Duration::from_secs(5), height_requested.notified())
            .await
            .unwrap();

        let progress = HyperSyncMessage::Block {
            block: None,
            repeated: Vec::new(),
            next_block: Some(43),
            subscription: cancel.child_token(),
        };

        hypersync_tx.send(progress).unwrap();
        let message = flash_message_with_identity(
            42,
            Some(&hash.to_string()),
            pool.pool_identifier,
            "0x1",
            0,
        );

        let live = HyperSyncMessage::Data {
            message,
            subscription: cancel.child_token(),
        };

        hypersync_tx.send(live).unwrap();
        let item = tokio::time::timeout(Duration::from_secs(5), data_rx.recv())
            .await
            .unwrap();

        let Some(DataEvent::DeFi(DefiData::PoolFlash(flash))) = item else {
            panic!("expected a live flash event after the failed snapshot, received {item:?}");
        };

        assert_eq!(flash.instrument_id, pool.instrument_id);
        assert_eq!(flash.block, 42);
        assert_eq!(flash.block_hash, Some(hash.to_string()));
        assert_eq!(flash.ts_event, timestamp);

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), process)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }

    #[cfg(not(madsim))]
    #[ignore = "runs only in the isolated process with a dummy HyperSync token"]
    #[tokio::test]
    async fn full_pending_queue_child() {
        let mut chain = Chain::from_chain_id(1).unwrap().clone();
        chain.hypersync_url = Some("http://127.0.0.1:1".to_string());
        let config = BlockchainDataClientConfig::builder()
            .chain(Arc::new(chain))
            .http_rpc_url("http://127.0.0.1:1".into())
            .use_hypersync_for_live_data(true)
            .build();
        let cancel = CancellationToken::new();
        let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (hypersync_tx, hypersync_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut core =
            BlockchainDataClientCore::new(config, None, Some(data_tx.into()), cancel.clone())
                .unwrap();
        core.cache
            .add_pool(weth_usdt_pool().as_ref().clone())
            .await
            .unwrap();

        let block = test_block(
            42,
            "0x4242424242424242424242424242424242424242424242424242424242424242",
            1_700_000_000_000_000_000,
        );
        let repeated_hash = "0x4343434343434343434343434343434343434343434343434343434343434343";
        let repeated = test_block(42, repeated_hash, 1_700_000_001_000_000_000);
        let pool_identifier = weth_usdt_pool().pool_identifier;
        let wrong = flash_message_with_identity(42, Some(&block.hash), pool_identifier, "0x2", 1);
        let hashless = flash_message_with_identity(42, None, pool_identifier, "0x3", 2);
        let oldest =
            flash_message_with_identity(42, Some(repeated_hash), pool_identifier, "0x1", 0);
        let later = flash_message(43);
        let subscription = cancel.child_token();

        for message in [wrong, hashless, oldest] {
            let data = HyperSyncMessage::Data {
                message,
                subscription: subscription.clone(),
            };

            hypersync_tx.send(data).unwrap();
        }

        for _ in 3..MAX_PENDING_POOL_MESSAGES {
            let data = HyperSyncMessage::Data {
                message: later.clone(),
                subscription: subscription.clone(),
            };

            hypersync_tx.send(data).unwrap();
        }

        let update = HyperSyncMessage::Block {
            block: Some(block),
            repeated: vec![repeated],
            next_block: Some(43),
            subscription: subscription.clone(),
        };

        hypersync_tx.send(update).unwrap();

        let data = HyperSyncMessage::Data {
            message: later,
            subscription,
        };

        hypersync_tx.send(data).unwrap();

        let process = tokio::spawn(BlockchainDataClient::process_messages(
            core,
            command_rx,
            hypersync_rx,
            cancel.clone(),
        ));

        let (block, repeat, event) = tokio::time::timeout(Duration::from_secs(5), async {
            (
                data_rx.recv().await,
                data_rx.recv().await,
                data_rx.recv().await,
            )
        })
        .await
        .unwrap();

        assert!(
            matches!(block, Some(DataEvent::DeFi(DefiData::Block(block))) if block.number == 42)
        );
        assert!(
            matches!(repeat, Some(DataEvent::DeFi(DefiData::Block(block))) if block.number == 42 && block.hash == repeated_hash)
        );
        assert!(
            matches!(event, Some(DataEvent::DeFi(DefiData::PoolFlash(event))) if event.block == 42 && event.log_index == 0 && event.block_hash.as_deref() == Some(repeated_hash) && event.ts_event == UnixNanos::from(1_700_000_001_000_000_000))
        );
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), process)
            .await
            .unwrap()
            .unwrap();
    }

    #[cfg(not(madsim))]
    #[ignore = "runs only in the isolated process with a dummy HyperSync token"]
    #[tokio::test]
    async fn stopped_block_feed_child() {
        let mut chain = Chain::from_chain_id(1).unwrap().clone();
        chain.hypersync_url = Some("http://127.0.0.1:1".to_string());
        let config = BlockchainDataClientConfig::builder()
            .chain(Arc::new(chain))
            .http_rpc_url("http://127.0.0.1:1".into())
            .use_hypersync_for_live_data(true)
            .build();
        let cancel = CancellationToken::new();
        let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();
        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (hypersync_tx, hypersync_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut core =
            BlockchainDataClientCore::new(config, None, Some(data_tx.into()), cancel.clone())
                .unwrap();
        let pool = weth_usdt_pool();
        core.cache.add_pool(pool.as_ref().clone()).await.unwrap();
        core.hypersync_client.set_live_sender(hypersync_tx.clone());
        BlockchainDataClient::subscribe_block_feed(&mut core, BlockFeedOwner::Explicit)
            .await
            .unwrap();
        let old_subscription = core.hypersync_client.blocks_subscription().unwrap().clone();

        let process = tokio::spawn(BlockchainDataClient::process_messages(
            core,
            command_rx,
            hypersync_rx,
            cancel.clone(),
        ));

        let hash = "0x4242424242424242424242424242424242424242424242424242424242424242";

        let old = HyperSyncMessage::Data {
            message: flash_message_with_identity(42, Some(hash), pool.pool_identifier, "0x1", 0),
            subscription: old_subscription.clone(),
        };

        hypersync_tx.send(old).unwrap();
        let marker = test_block(41, hash, 41);

        let update = HyperSyncMessage::Block {
            block: Some(marker),
            repeated: Vec::new(),
            next_block: None,
            subscription: old_subscription.clone(),
        };

        hypersync_tx.send(update).unwrap();
        let marker = tokio::time::timeout(Duration::from_secs(5), data_rx.recv())
            .await
            .unwrap();
        assert!(
            matches!(marker, Some(DataEvent::DeFi(DefiData::Block(block))) if block.number == 41)
        );

        let command = UnsubscribeBlocks::new(
            Blockchain::Ethereum,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        let command = DefiDataCommand::Unsubscribe(DefiUnsubscribeCommand::Blocks(command));
        command_tx.send(command).unwrap();
        tokio::time::timeout(Duration::from_secs(5), old_subscription.cancelled())
            .await
            .unwrap();

        let pool_identifier = pool.pool_identifier;
        let late = flash_message_with_identity(42, Some(hash), pool_identifier, "0x2", 2);

        let late = HyperSyncMessage::Data {
            message: late,
            subscription: old_subscription,
        };

        hypersync_tx.send(late).unwrap();
        let fresh_subscription = cancel.child_token();
        let block = test_block(42, hash, 42);

        let update = HyperSyncMessage::Block {
            block: Some(block),
            repeated: Vec::new(),
            next_block: Some(43),
            subscription: fresh_subscription.clone(),
        };

        hypersync_tx.send(update).unwrap();
        let fresh = flash_message_with_identity(42, Some(hash), pool_identifier, "0x3", 3);

        let fresh = HyperSyncMessage::Data {
            message: fresh,
            subscription: fresh_subscription,
        };

        hypersync_tx.send(fresh).unwrap();

        let (block, event) = tokio::time::timeout(Duration::from_secs(5), async {
            (data_rx.recv().await, data_rx.recv().await)
        })
        .await
        .unwrap();

        assert!(
            matches!(block, Some(DataEvent::DeFi(DefiData::Block(block))) if block.number == 42)
        );
        assert!(
            matches!(event, Some(DataEvent::DeFi(DefiData::PoolFlash(event))) if event.block == 42 && event.log_index == 3)
        );
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), process)
            .await
            .unwrap()
            .unwrap();
    }

    fn fixture_hash(hash: &str) -> B256 {
        B256::from_str(hash).expect("fixture block hash must be valid")
    }

    #[rstest]
    fn pool_event_metadata_matches_after_block_cache_update() {
        let chain = Arc::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
        );
        let mut cache = BlockchainCache::new(chain);
        let msg = flash_message(42);

        assert_eq!(
            BlockchainDataClient::pool_event_block_number(&msg),
            Some(42)
        );
        assert!(!BlockchainDataClient::pool_event_has_block_metadata(
            &msg, 42, &cache, false
        ));

        let block = test_block(
            42,
            "0x1111111111111111111111111111111111111111111111111111111111111111",
            1_700_000_000_000_000_000,
        );
        cache
            .cache_block_metadata(&block)
            .expect("test block hash must be valid");

        assert!(BlockchainDataClient::pool_event_has_block_metadata(
            &msg, 42, &cache, false
        ));
    }

    #[rstest]
    fn queue_pending_pool_message_drops_oldest_entry_at_cap() {
        let chain = Arc::new(Chain::from_chain_id(1).unwrap().clone());
        let cache = BlockchainCache::new(chain);
        let mut pending = VecDeque::new();

        for block_number in 0..MAX_PENDING_POOL_MESSAGES {
            BlockchainDataClient::queue_pending_pool_message(
                &mut pending,
                swap_message(block_number as u64),
                &cache,
                false,
            );
        }

        BlockchainDataClient::queue_pending_pool_message(
            &mut pending,
            swap_message(MAX_PENDING_POOL_MESSAGES as u64),
            &cache,
            false,
        );

        assert_eq!(pending.len(), MAX_PENDING_POOL_MESSAGES);
        assert_eq!(
            BlockchainDataClient::pool_event_block_number(pending.front().unwrap()),
            Some(1)
        );
        assert_eq!(
            BlockchainDataClient::pool_event_block_number(pending.back().unwrap()),
            Some(MAX_PENDING_POOL_MESSAGES as u64)
        );
    }

    #[rstest]
    #[case::matching(Some(B256::repeat_byte(0x42)), Some(42))]
    #[case::conflicting(Some(B256::repeat_byte(0x43)), None)]
    #[case::hashless(None, None)]
    fn hypersync_full_queue_resolves_only_a_verified_head_during_stall(
        #[case] observed_hash: Option<B256>,
        #[case] expected_block: Option<u64>,
    ) {
        let chain = Arc::new(Chain::from_chain_id(1).unwrap().clone());
        let mut cache = BlockchainCache::new(chain);
        let hash = B256::repeat_byte(0x42).to_string();
        cache
            .cache_block_metadata(&test_block(42, &hash, 42))
            .unwrap();
        cache
            .cache_block_metadata(&test_block(43, &hash, 43))
            .unwrap();
        let pool = weth_usdt_pool().pool_identifier;
        let observed_hash = observed_hash.map(|hash| hash.to_string());
        let head = flash_message_with_identity(42, observed_hash.as_deref(), pool, "0x1", 0);
        let next = flash_message_with_identity(43, Some(&hash), pool, "0x2", 1);
        let mut pending = VecDeque::from([head, next.clone()]);
        pending.resize(MAX_PENDING_POOL_MESSAGES, flash_message(44));

        let released = BlockchainDataClient::ready_live_blockchain_message(
            flash_message(45),
            &cache,
            &mut pending,
            Some(42),
        );

        assert_eq!(
            released
                .as_ref()
                .and_then(BlockchainDataClient::pool_event_block_number),
            expected_block
        );
        assert_eq!(
            released
                .as_ref()
                .and_then(BlockchainDataClient::pool_event_block_hash),
            expected_block.map(|_| B256::repeat_byte(0x42))
        );
        assert_eq!(pending.len(), MAX_PENDING_POOL_MESSAGES);
        assert_eq!(
            pending
                .front()
                .and_then(BlockchainDataClient::pool_event_identity),
            BlockchainDataClient::pool_event_identity(&next)
        );
        assert_eq!(
            pending
                .back()
                .and_then(BlockchainDataClient::pool_event_block_number),
            Some(45)
        );
    }

    #[rstest]
    fn drain_pending_pool_messages_releases_events_after_block_metadata_is_cached() {
        let chain = Arc::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
        );
        let mut cache = BlockchainCache::new(chain);
        let block_42 = test_block(
            42,
            "0x4242424242424242424242424242424242424242424242424242424242424242",
            1_700_000_000_000_000_000,
        );
        cache
            .cache_block_metadata(&block_42)
            .expect("test block hash must be valid");
        let mut pending = VecDeque::from([flash_message(41), flash_message(42)]);

        let ready_messages =
            BlockchainDataClient::drain_pending_pool_messages(&mut pending, &cache, None);

        assert_eq!(ready_messages.len(), 1);
        assert_eq!(
            BlockchainDataClient::pool_event_block_number(&ready_messages[0]),
            Some(42)
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(
            BlockchainDataClient::pool_event_block_number(pending.front().unwrap()),
            Some(41)
        );

        let block_41 = test_block(
            41,
            "0x4141414141414141414141414141414141414141414141414141414141414141",
            1_700_000_000_000_000_001,
        );
        cache
            .cache_block_metadata(&block_41)
            .expect("test block hash must be valid");

        let ready_messages =
            BlockchainDataClient::drain_pending_pool_messages(&mut pending, &cache, None);

        assert_eq!(ready_messages.len(), 1);
        assert_eq!(
            BlockchainDataClient::pool_event_block_number(&ready_messages[0]),
            Some(41)
        );
        assert!(pending.is_empty());
    }

    #[rstest]
    fn ready_live_blockchain_message_queues_until_block_metadata_is_cached() {
        let chain = Arc::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
        );
        let mut cache = BlockchainCache::new(chain);
        let mut pending = VecDeque::new();

        let message = BlockchainDataClient::ready_live_blockchain_message(
            flash_message(42),
            &cache,
            &mut pending,
            None,
        );

        assert!(message.is_none());
        assert_eq!(pending.len(), 1);
        assert_eq!(
            BlockchainDataClient::pool_event_block_number(pending.front().unwrap()),
            Some(42)
        );

        let block = test_block(
            42,
            "0x1111111111111111111111111111111111111111111111111111111111111111",
            1_700_000_000_000_000_000,
        );
        cache
            .cache_block_metadata(&block)
            .expect("test block hash must be valid");

        let message = BlockchainDataClient::ready_live_blockchain_message(
            BlockchainMessage::Block(block),
            &cache,
            &mut pending,
            None,
        );
        let ready_messages =
            BlockchainDataClient::drain_pending_pool_messages(&mut pending, &cache, None);

        assert!(matches!(message, Some(BlockchainMessage::Block(_))));
        assert_eq!(ready_messages.len(), 1);
        assert_eq!(
            BlockchainDataClient::pool_event_block_number(&ready_messages[0]),
            Some(42)
        );
        assert!(pending.is_empty());
    }

    #[rstest]
    #[case::missing(None)]
    #[case::conflicting(Some(
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    ))]
    fn hypersync_drops_events_without_matching_metadata_after_progress(
        #[case] cached_hash: Option<&str>,
    ) {
        let chain = Arc::new(Chain::from_chain_id(1).unwrap().clone());
        let mut cache = BlockchainCache::new(chain);
        let mut pending = VecDeque::new();
        let expected_hash = "0x4242424242424242424242424242424242424242424242424242424242424242";
        let pool = weth_usdt_pool().pool_identifier;
        let skipped = flash_message_with_identity(42, Some(expected_hash), pool, "0x1", 0);

        if let Some(cached_hash) = cached_hash {
            let block = test_block(42, cached_hash, 41);
            cache.cache_block_metadata(&block).unwrap();
        }

        let later = test_block(43, expected_hash, 43);
        cache.cache_block_metadata(&later).unwrap();

        let first = BlockchainDataClient::ready_live_blockchain_message(
            skipped.clone(),
            &cache,
            &mut pending,
            Some(42),
        );
        let second = BlockchainDataClient::ready_live_blockchain_message(
            flash_message_with_identity(43, Some(expected_hash), pool, "0x2", 1),
            &cache,
            &mut pending,
            Some(42),
        );
        assert!(first.is_none());
        assert!(second.is_none());
        assert_eq!(pending.len(), 2);

        let ready =
            BlockchainDataClient::drain_pending_pool_messages(&mut pending, &cache, Some(44));
        let numbers: Vec<_> = ready
            .iter()
            .map(|message| BlockchainDataClient::pool_event_block_number(message).unwrap())
            .collect();
        let late = BlockchainDataClient::ready_live_blockchain_message(
            skipped,
            &cache,
            &mut pending,
            Some(44),
        );

        assert_eq!(numbers, [43]);
        assert!(late.is_none());
        assert!(pending.is_empty());
        assert_eq!(cache.get_block_hash(42), cached_hash.map(fixture_hash));
        assert_eq!(
            cache.get_block_timestamp(42).copied(),
            cached_hash.map(|_| UnixNanos::from(41))
        );
    }

    #[rstest]
    #[case(swap_message_with_identity)]
    #[case(mint_message_with_identity)]
    #[case(burn_message_with_identity)]
    #[case(collect_message_with_identity)]
    #[case(flash_message_with_identity)]
    #[case(fee_protocol_update_message_with_identity)]
    #[case(fee_protocol_collect_message_with_identity)]
    fn pool_event_with_mismatched_block_hash_defers_until_matching_metadata_arrives(
        #[case] message_with_identity: fn(
            u64,
            Option<&str>,
            PoolIdentifier,
            &str,
            u32,
        ) -> BlockchainMessage,
    ) {
        let chain = Arc::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
        );
        let mut cache = BlockchainCache::new(chain);
        let mut pending = VecDeque::new();
        let pool_identifier = weth_usdt_pool().pool_identifier;

        let superseded = test_block(
            42,
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            1_700_000_000_000_000_000,
        );
        cache
            .cache_block_metadata(&superseded)
            .expect("test block hash must be valid");

        let message = BlockchainDataClient::ready_live_blockchain_message(
            message_with_identity(
                42,
                Some("0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"),
                pool_identifier,
                "0xdeadbeef",
                7,
            ),
            &cache,
            &mut pending,
            None,
        );

        assert!(message.is_none());
        assert_eq!(pending.len(), 1);

        let canonical = test_block(
            42,
            "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            1_700_000_000_000_000_001,
        );
        cache
            .cache_block_metadata(&canonical)
            .expect("test block hash must be valid");
        let ready_messages =
            BlockchainDataClient::drain_pending_pool_messages(&mut pending, &cache, None);

        assert_eq!(ready_messages.len(), 1);
        let expected_observed =
            fixture_hash("0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB");
        assert_eq!(
            BlockchainDataClient::pool_event_block_hash(&ready_messages[0]),
            Some(expected_observed)
        );
        let expected_cached =
            fixture_hash("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(cache.get_block_hash(42), Some(expected_cached));
        assert_eq!(
            cache.get_block_timestamp(42),
            Some(&UnixNanos::from(1_700_000_000_000_000_001))
        );
        assert!(pending.is_empty());

        let message = BlockchainDataClient::ready_live_blockchain_message(
            message_with_identity(
                42,
                Some("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
                pool_identifier,
                "0xf00",
                8,
            ),
            &cache,
            &mut pending,
            None,
        );

        assert!(message.is_some());
        assert!(pending.is_empty());
    }

    #[rstest]
    #[case(swap_message_with_identity)]
    #[case(mint_message_with_identity)]
    #[case(burn_message_with_identity)]
    #[case(collect_message_with_identity)]
    #[case(flash_message_with_identity)]
    #[case(fee_protocol_update_message_with_identity)]
    #[case(fee_protocol_collect_message_with_identity)]
    fn removed_pool_log_purges_matching_pending_message_before_metadata_release(
        #[case] message_with_identity: fn(
            u64,
            Option<&str>,
            PoolIdentifier,
            &str,
            u32,
        ) -> BlockchainMessage,
    ) {
        let chain = Arc::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
        );
        let mut cache = BlockchainCache::new(chain);
        let mut pending = VecDeque::new();
        let pool_identifier = weth_usdt_pool().pool_identifier;

        let message = BlockchainDataClient::ready_live_blockchain_message(
            message_with_identity(42, None, pool_identifier, "0xdeadbeef", 42),
            &cache,
            &mut pending,
            None,
        );

        assert!(message.is_none());
        assert_eq!(pending.len(), 1);

        let message = BlockchainDataClient::ready_live_blockchain_message(
            removed_pool_message(pool_identifier, "0xdeadbeef", 42),
            &cache,
            &mut pending,
            None,
        );

        assert!(message.is_none());
        assert!(pending.is_empty());

        let block = test_block(
            42,
            "0x4242424242424242424242424242424242424242424242424242424242424242",
            1_700_000_000_000_000_000,
        );
        cache
            .cache_block_metadata(&block)
            .expect("test block hash must be valid");
        let ready_messages =
            BlockchainDataClient::drain_pending_pool_messages(&mut pending, &cache, None);

        assert!(ready_messages.is_empty());
        assert!(pending.is_empty());
    }

    #[rstest]
    fn removed_pool_log_purges_only_exact_identity_and_preserves_order() {
        let chain = Arc::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
        );
        let mut cache = BlockchainCache::new(chain);
        let pool_identifier = weth_usdt_pool().pool_identifier;
        let other_pool_identifier =
            PoolIdentifier::from_address(address!("2222222222222222222222222222222222222222"));
        let mut pending = VecDeque::from([
            swap_message_with_identity(42, None, other_pool_identifier, "0xdeadbeef", 42),
            swap_message_with_identity(42, None, pool_identifier, "0xdeadbeef", 42),
            swap_message_with_identity(42, None, pool_identifier, "0xdeadbef0", 42),
            swap_message_with_identity(42, None, pool_identifier, "0xdeadbeef", 43),
        ]);
        let expected = vec![
            (other_pool_identifier, "0xdeadbeef", 42),
            (pool_identifier, "0xdeadbef0", 42),
            (pool_identifier, "0xdeadbeef", 43),
        ];

        let message = BlockchainDataClient::ready_live_blockchain_message(
            removed_pool_message(pool_identifier, "0xDEADBEEF", 42),
            &cache,
            &mut pending,
            None,
        );

        assert!(message.is_none());
        let pending_identities: Vec<_> = pending.iter().map(swap_identity).collect();
        assert_eq!(pending_identities, expected);

        let block = test_block(
            42,
            "0x4242424242424242424242424242424242424242424242424242424242424242",
            1_700_000_000_000_000_000,
        );
        cache
            .cache_block_metadata(&block)
            .expect("test block hash must be valid");
        let ready_messages =
            BlockchainDataClient::drain_pending_pool_messages(&mut pending, &cache, None);

        let ready_identities: Vec<_> = ready_messages.iter().map(swap_identity).collect();
        assert_eq!(ready_identities, expected);
        assert!(pending.is_empty());
    }

    #[rstest]
    fn removed_pool_log_without_pending_match_is_noop() {
        let chain = Arc::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
        );
        let mut cache = BlockchainCache::new(chain);
        let mut pending = VecDeque::new();
        let pool_identifier = weth_usdt_pool().pool_identifier;

        let message = BlockchainDataClient::ready_live_blockchain_message(
            removed_pool_message(pool_identifier, "0xdeadbeef", 42),
            &cache,
            &mut pending,
            None,
        );

        assert!(message.is_none());
        assert!(pending.is_empty());

        let message = BlockchainDataClient::ready_live_blockchain_message(
            swap_message_with_identity(42, None, pool_identifier, "0xdeadbeef", 42),
            &cache,
            &mut pending,
            None,
        );

        assert!(message.is_none());
        assert_eq!(pending.len(), 1);

        let block = test_block(
            42,
            "0x4242424242424242424242424242424242424242424242424242424242424242",
            1_700_000_000_000_000_000,
        );
        cache
            .cache_block_metadata(&block)
            .expect("test block hash must be valid");
        let ready_messages =
            BlockchainDataClient::drain_pending_pool_messages(&mut pending, &cache, None);

        assert_eq!(ready_messages.len(), 1);
        assert_eq!(
            swap_identity(&ready_messages[0]),
            (pool_identifier, "0xdeadbeef", 42)
        );
        assert!(pending.is_empty());
    }

    fn removed_pool_message(
        pool_identifier: PoolIdentifier,
        transaction_hash: &str,
        log_index: u32,
    ) -> BlockchainMessage {
        BlockchainMessage::PoolLogRemoved {
            pool_identifier,
            transaction_hash: transaction_hash.to_string(),
            log_index,
        }
    }

    fn swap_message(block_number: u64) -> BlockchainMessage {
        let pool = weth_usdt_pool();
        swap_message_with_identity(block_number, None, pool.pool_identifier, "0x1", 0)
    }

    fn swap_message_with_identity(
        block_number: u64,
        block_hash: Option<&str>,
        pool_identifier: PoolIdentifier,
        transaction_hash: &str,
        log_index: u32,
    ) -> BlockchainMessage {
        let pool = weth_usdt_pool();
        let address = address!("1111111111111111111111111111111111111111");

        BlockchainMessage::SwapEvent(SwapEvent::new(
            Arc::clone(&pool.dex),
            pool_identifier,
            block_number,
            block_hash.map(fixture_hash),
            transaction_hash.to_string(),
            0,
            log_index,
            address,
            address,
            I256::ZERO,
            I256::ZERO,
            U160::ZERO,
            0,
            0,
        ))
    }

    fn swap_identity(msg: &BlockchainMessage) -> (PoolIdentifier, &str, u32) {
        let BlockchainMessage::SwapEvent(event) = msg else {
            panic!("expected swap message");
        };

        (
            event.pool_identifier,
            &event.transaction_hash,
            event.log_index,
        )
    }

    fn test_block(number: u64, hash: &str, timestamp: u64) -> Block {
        Block::new(
            hash.to_string(),
            "0x0".to_string(),
            number,
            Ustr::from("0x0000000000000000000000000000000000000000"),
            30_000_000,
            21_000,
            UnixNanos::from(timestamp),
            Some(Blockchain::Ethereum),
        )
    }

    fn flash_message(block_number: u64) -> BlockchainMessage {
        let pool = weth_usdt_pool();
        flash_message_with_identity(block_number, None, pool.pool_identifier, "0x1", 0)
    }

    fn flash_message_with_identity(
        block_number: u64,
        block_hash: Option<&str>,
        pool_identifier: PoolIdentifier,
        transaction_hash: &str,
        log_index: u32,
    ) -> BlockchainMessage {
        let pool = weth_usdt_pool();
        let address = address!("1111111111111111111111111111111111111111");

        BlockchainMessage::FlashEvent(FlashEvent::new(
            Arc::clone(&pool.dex),
            pool_identifier,
            block_number,
            block_hash.map(fixture_hash),
            transaction_hash.to_string(),
            0,
            log_index,
            address,
            address,
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
        ))
    }

    fn mint_message_with_identity(
        block_number: u64,
        block_hash: Option<&str>,
        pool_identifier: PoolIdentifier,
        transaction_hash: &str,
        log_index: u32,
    ) -> BlockchainMessage {
        let pool = weth_usdt_pool();
        let address = address!("1111111111111111111111111111111111111111");

        BlockchainMessage::MintEvent(MintEvent::new(
            Arc::clone(&pool.dex),
            pool_identifier,
            block_number,
            block_hash.map(fixture_hash),
            transaction_hash.to_string(),
            0,
            log_index,
            address,
            address,
            0,
            0,
            0,
            U256::ZERO,
            U256::ZERO,
        ))
    }

    fn burn_message_with_identity(
        block_number: u64,
        block_hash: Option<&str>,
        pool_identifier: PoolIdentifier,
        transaction_hash: &str,
        log_index: u32,
    ) -> BlockchainMessage {
        let pool = weth_usdt_pool();
        let address = address!("1111111111111111111111111111111111111111");

        BlockchainMessage::BurnEvent(BurnEvent::new(
            Arc::clone(&pool.dex),
            pool_identifier,
            block_number,
            block_hash.map(fixture_hash),
            transaction_hash.to_string(),
            0,
            log_index,
            address,
            0,
            0,
            0,
            U256::ZERO,
            U256::ZERO,
        ))
    }

    fn collect_message_with_identity(
        block_number: u64,
        block_hash: Option<&str>,
        pool_identifier: PoolIdentifier,
        transaction_hash: &str,
        log_index: u32,
    ) -> BlockchainMessage {
        let pool = weth_usdt_pool();
        let address = address!("1111111111111111111111111111111111111111");

        BlockchainMessage::CollectEvent(CollectEvent::new(
            Arc::clone(&pool.dex),
            pool_identifier,
            block_number,
            block_hash.map(fixture_hash),
            transaction_hash.to_string(),
            0,
            log_index,
            address,
            address,
            0,
            0,
            0,
            0,
        ))
    }

    fn fee_protocol_update_message_with_identity(
        block_number: u64,
        block_hash: Option<&str>,
        pool_identifier: PoolIdentifier,
        transaction_hash: &str,
        log_index: u32,
    ) -> BlockchainMessage {
        let pool = weth_usdt_pool();

        BlockchainMessage::FeeProtocolUpdateEvent(FeeProtocolUpdateEvent::new(
            Arc::clone(&pool.dex),
            pool_identifier,
            block_number,
            block_hash.map(fixture_hash),
            transaction_hash.to_string(),
            0,
            log_index,
            0,
            0,
        ))
    }

    fn fee_protocol_collect_message_with_identity(
        block_number: u64,
        block_hash: Option<&str>,
        pool_identifier: PoolIdentifier,
        transaction_hash: &str,
        log_index: u32,
    ) -> BlockchainMessage {
        let pool = weth_usdt_pool();
        let address = address!("1111111111111111111111111111111111111111");

        BlockchainMessage::FeeProtocolCollectEvent(FeeProtocolCollectEvent::new(
            Arc::clone(&pool.dex),
            pool_identifier,
            block_number,
            block_hash.map(fixture_hash),
            transaction_hash.to_string(),
            0,
            log_index,
            address,
            address,
            0,
            0,
        ))
    }

    fn weth_usdt_pool() -> Arc<Pool> {
        let chain = Arc::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
        );
        let dex = Arc::clone(
            &get_dex_extended(chain.name, &DexType::UniswapV3)
                .expect("Ethereum UniswapV3 should be registered")
                .dex,
        );
        let pool_address = address!("4e68ccd3e89f51c3074ca5072bbac773960dfa36");
        let token0 = Token::new(
            Arc::clone(&chain),
            address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
            "Wrapped Ether".to_string(),
            "WETH".to_string(),
            18,
        );
        let token1 = Token::new(
            Arc::clone(&chain),
            address!("dAC17F958D2ee523a2206206994597C13D831ec7"),
            "Tether USD".to_string(),
            "USDT".to_string(),
            6,
        );

        Arc::new(Pool::new(
            chain,
            dex,
            pool_address,
            PoolIdentifier::from_address(pool_address),
            WETH_USDT_CREATION_BLOCK,
            token0,
            token1,
            Some(3_000),
            Some(60),
            UnixNanos::default(),
        ))
    }
}
