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

use std::{cmp::max, collections::BTreeMap, sync::Arc};

use ahash::AHashMap;
use alloy::primitives::B256;
use anyhow::Context;
use futures_util::StreamExt;
use nautilus_common::{live::sender::EventSender, messages::DataEvent};
use nautilus_core::{
    UnixNanos, hex,
    string::{formatting::Separable, secret::REDACTED},
};
use nautilus_live::SocketControl;
use nautilus_model::defi::{
    Block, Blockchain, DexType, Pool, PoolIdentifier, PoolLiquidityUpdate, PoolProfiler, PoolSwap,
    SharedChain, SharedDex, SharedPool,
    data::{
        DefiData, DexPoolData, PoolFeeCollect, PoolFeeProtocolCollect, PoolFeeProtocolUpdate,
        PoolFlash,
        block::{BLOCK_SCOPED_SNAPSHOT_INDEX, BlockPosition},
    },
    pool_analysis::{compare::compare_pool_profiler_detailed, snapshot::PoolSnapshot},
    reporting::{BlockchainSyncReportItems, BlockchainSyncReporter},
    tick_map::tick::PoolTick,
};
use nautilus_network::websocket::TransportBackend;

use crate::{
    cache::{BlockchainCache, PoolEventSyncState},
    config::BlockchainDataClientConfig,
    contracts::{
        erc20::Erc20Contract,
        uniswap_v3_pool::{FeeProtocolEncoding, UniswapV3PoolContract},
    },
    data::{block_hash_matches, subscription::DefiDataSubscriptionManager},
    events::{
        burn::BurnEvent, collect::CollectEvent, fee_protocol_collect::FeeProtocolCollectEvent,
        fee_protocol_update::FeeProtocolUpdateEvent, flash::FlashEvent, mint::MintEvent,
        swap::SwapEvent,
    },
    exchanges::{extended::DexExtended, get_dex_extended},
    hypersync::{
        client::{HyperSyncClient, PoolEventStreamItem},
        log::{extract_block_number, extract_event_signature_bytes},
    },
    rpc::{
        BlockchainRpcClient, BlockchainRpcClientAny,
        chains::{
            arbitrum::ArbitrumRpcClient, base::BaseRpcClient, bsc::BscRpcClient,
            ethereum::EthereumRpcClient, polygon::PolygonRpcClient,
        },
        http::BlockchainHttpRpcClient,
        types::BlockchainMessage,
    },
    services::PoolDiscoveryService,
};

const BLOCKS_PROCESS_IN_SYNC_REPORT: u64 = 50_000;
const POOL_EVENT_BLOCK_BATCH_SIZE: usize = 20_000;
const POOL_EVENT_SYNC_VERSION_LEGACY: u32 = 0;
const POOL_EVENT_SYNC_VERSION_PROTOCOL_FEE: u32 = 1;
// Give each added family a new introduction version, then advance this current version
const POOL_EVENT_SYNC_VERSION: u32 = POOL_EVENT_SYNC_VERSION_PROTOCOL_FEE;
// Block-scoped RPC snapshots include the whole block, so same-block replay must skip every log.

#[derive(Clone, Debug, PartialEq, Eq)]
struct PoolEventFamily {
    name: &'static str,
    signature: String,
    introduced_version: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PoolEventSyncRange {
    from_block: u64,
    families: Vec<PoolEventFamily>,
}

/// Core blockchain data client responsible for fetching, processing, and caching blockchain data.
///
/// This struct encapsulates the core functionality for interacting with blockchain networks,
/// including syncing historical data, processing real-time events, and managing cached entities.
#[derive(Debug)]
pub struct BlockchainDataClientCore {
    /// The blockchain being targeted by this client instance.
    pub chain: SharedChain,
    /// The configuration for the data client.
    pub config: BlockchainDataClientConfig,
    /// Local cache for blockchain entities.
    pub cache: BlockchainCache,
    /// Interface for interacting with ERC20 token contracts.
    tokens: Erc20Contract,
    /// Interface for interacting with `UniswapV3` pool contracts.
    univ3_pool: UniswapV3PoolContract,
    /// Client for the HyperSync data indexing service.
    pub hypersync_client: HyperSyncClient,
    /// Optional WebSocket RPC client for direct blockchain node communication.
    pub rpc_client: Option<BlockchainRpcClientAny>,
    /// Manages subscriptions for various DEX events (swaps, mints, burns).
    pub subscription_manager: DefiDataSubscriptionManager,
    /// Channel sender for data events.
    data_tx: Option<EventSender<DataEvent>>,
    /// Cancellation token for graceful shutdown of long-running operations.
    cancellation_token: tokio_util::sync::CancellationToken,
}

/// Outcome of validating a pool snapshot against on-chain state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotValidation {
    /// Hydrated from chain and matched the profiler state.
    OnChain,
    /// Emitted from deterministic replay and not checked against chain (the RPC could not serve the
    /// block, or validation was skipped). Usable as a replay start point.
    Replay,
    /// Hydrated from chain and did not match the profiler state. Not usable as a replay start point.
    Invalid,
}

impl SnapshotValidation {
    /// Returns `true` if the snapshot is usable as a replay start point.
    #[must_use]
    pub const fn is_usable(self) -> bool {
        !matches!(self, Self::Invalid)
    }

    /// Returns the database/JSON token for this state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnChain => "on_chain",
            Self::Replay => "replay",
            Self::Invalid => "invalid",
        }
    }

    /// Parses the database/JSON token into a [`SnapshotValidation`].
    ///
    /// Returns `None` for an unrecognized token.
    #[must_use]
    pub fn from_db_token(token: &str) -> Option<Self> {
        match token {
            "on_chain" => Some(Self::OnChain),
            "replay" => Some(Self::Replay),
            "invalid" => Some(Self::Invalid),
            _ => None,
        }
    }
}

impl BlockchainDataClientCore {
    /// Creates a new instance of [`BlockchainDataClientCore`].
    ///
    /// # Errors
    ///
    /// Returns an error if DEX selections contain duplicates or RPC or HyperSync initialization fails.
    pub fn new(
        config: BlockchainDataClientConfig,
        hypersync_tx: Option<tokio::sync::mpsc::UnboundedSender<BlockchainMessage>>,
        data_tx: Option<EventSender<DataEvent>>,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<Self> {
        config.validate()?;

        let chain = Arc::clone(&config.chain);
        let cache = BlockchainCache::new(Arc::clone(&chain));

        // Log RPC endpoints being used
        log::debug!(
            "Initializing blockchain data client for '{}' with HTTP RPC: {}",
            chain.name,
            REDACTED
        );

        let rpc_client = if let (false, Some(wss_rpc_url)) = (
            config.use_hypersync_for_live_data,
            config.wss_rpc_url.as_ref(),
        ) {
            log::debug!("WebSocket RPC URL: {REDACTED}");
            Some(Self::initialize_rpc_client(
                chain.name,
                wss_rpc_url.clone().into_inner(),
                config.transport_backend,
                config.proxy_url.clone().map(|value| value.into_inner()),
            ))
        } else {
            log::debug!("Using HyperSync for live data (no WebSocket RPC)");
            None
        };
        let http_rpc_client = Arc::new(BlockchainHttpRpcClient::new(
            config.http_rpc_url.clone().into_inner(),
            config.rpc_requests_per_second,
            config.proxy_url.clone().map(|value| value.into_inner()),
        )?);
        let multicall_calls_per_rpc_request = config.multicall_calls_per_rpc_request;
        let erc20_contract = Erc20Contract::new(
            Arc::clone(&http_rpc_client),
            config.pool_filters.remove_pools_with_empty_erc20fields,
        );

        let hypersync_client =
            HyperSyncClient::new(Arc::clone(&chain), hypersync_tx, cancellation_token.clone())?;
        Ok(Self {
            chain,
            config,
            rpc_client,
            tokens: erc20_contract,
            univ3_pool: UniswapV3PoolContract::new(
                http_rpc_client,
                multicall_calls_per_rpc_request,
            ),
            cache,
            hypersync_client,
            subscription_manager: DefiDataSubscriptionManager::new(),
            data_tx,
            cancellation_token,
        })
    }

    /// Configures socket state reporting and reconnect control for direct RPC data.
    pub fn set_socket_control(&mut self, control: SocketControl) {
        if let Some(rpc_client) = &mut self.rpc_client {
            rpc_client.set_socket_control(control);
        }
    }

    /// Initializes the database connection for the blockchain cache.
    pub async fn initialize_cache_database(&mut self) {
        if let Some(pg_connect_options) = &self.config.postgres_cache_database_config {
            log::debug!(
                "Initializing blockchain cache on database '{}'",
                pg_connect_options.database
            );
            self.cache
                .initialize_database(pg_connect_options.clone().into())
                .await;
        }
    }

    /// Creates an appropriate blockchain RPC client for the specified blockchain.
    fn initialize_rpc_client(
        blockchain: Blockchain,
        wss_rpc_url: String,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
    ) -> BlockchainRpcClientAny {
        let mut client = match blockchain {
            Blockchain::Ethereum => {
                BlockchainRpcClientAny::Ethereum(EthereumRpcClient::new(wss_rpc_url, proxy_url))
            }
            Blockchain::Polygon => {
                BlockchainRpcClientAny::Polygon(PolygonRpcClient::new(wss_rpc_url, proxy_url))
            }
            Blockchain::Base => {
                BlockchainRpcClientAny::Base(BaseRpcClient::new(wss_rpc_url, proxy_url))
            }
            Blockchain::Arbitrum => {
                BlockchainRpcClientAny::Arbitrum(ArbitrumRpcClient::new(wss_rpc_url, proxy_url))
            }
            Blockchain::Bsc => {
                BlockchainRpcClientAny::Bsc(BscRpcClient::new(wss_rpc_url, proxy_url))
            }
            _ => panic!("Unsupported blockchain {blockchain} for RPC connection"),
        };
        client.set_transport_backend(transport_backend);
        client
    }

    /// Establishes connections to all configured data sources and initializes the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if DEX selections contain duplicates, cache initialization fails, or
    /// connection setup fails.
    pub async fn connect(&mut self) -> anyhow::Result<()> {
        self.config.validate()?;

        log::debug!(
            "Connecting blockchain data client for '{}'",
            self.chain.name
        );
        self.initialize_cache_database().await;

        if let Some(ref mut rpc_client) = self.rpc_client {
            rpc_client.connect().await?;
        }

        let from_block = self.determine_from_block();

        log::debug!(
            "Connecting to blockchain data source for '{}' from block {}",
            self.chain.name,
            from_block.separate_with_commas()
        );

        // Initialize the chain and register the Dex exchanges in the cache.
        self.cache.initialize_chain().await;
        // Import the cached blockchain data.
        self.cache.connect(from_block).await?;
        // TODO disable block syncing for now as we don't have timestamps yet configured
        // Sync the remaining blocks which are missing.
        // self.sync_blocks(Some(from_block), None).await?;
        for dex in self.config.dex_ids.clone() {
            self.register_dex_exchange(dex).await?;
            self.sync_exchange_pools(&dex, from_block, None, false)
                .await?;
        }

        Ok(())
    }

    /// Syncs blocks with consistency checks to ensure data integrity.
    ///
    /// # Errors
    ///
    /// Returns an error if block syncing fails or if consistency checks fail.
    pub async fn sync_blocks_checked(
        &mut self,
        from_block: u64,
        to_block: Option<u64>,
    ) -> anyhow::Result<()> {
        if let Some(blocks_status) = self.cache.get_cache_block_consistency_status().await {
            // If blocks are consistent proceed with copy command.
            if blocks_status.is_consistent() {
                log::debug!(
                    "Cache is consistent: no gaps detected (last continuous block: {})",
                    blocks_status.last_continuous_block
                );
                let target_block = max(blocks_status.max_block + 1, from_block);
                log::debug!(
                    "Starting fast sync with COPY from block {}",
                    target_block.separate_with_commas()
                );
                self.sync_blocks(target_block, to_block, true).await?;
            } else {
                let gap_size = blocks_status.max_block - blocks_status.last_continuous_block;
                log::debug!(
                    "Cache inconsistency detected: {} blocks missing between {} and {}",
                    gap_size,
                    blocks_status.last_continuous_block + 1,
                    blocks_status.max_block
                );

                log::debug!(
                    "Block syncing Phase 1: Filling gaps with INSERT (blocks {} to {})",
                    blocks_status.last_continuous_block + 1,
                    blocks_status.max_block
                );
                self.sync_blocks(
                    blocks_status.last_continuous_block + 1,
                    Some(blocks_status.max_block),
                    false,
                )
                .await?;

                log::debug!(
                    "Block syncing Phase 2: Continuing with fast COPY from block {}",
                    (blocks_status.max_block + 1).separate_with_commas()
                );
                self.sync_blocks(blocks_status.max_block + 1, to_block, true)
                    .await?;
            }
        } else {
            self.sync_blocks(from_block, to_block, true).await?;
        }

        Ok(())
    }

    /// Synchronizes blockchain data by fetching and caching all blocks from the starting block to the current chain head.
    ///
    /// # Errors
    ///
    /// Returns an error if block fetching, caching, or database operations fail.
    pub async fn sync_blocks(
        &mut self,
        from_block: u64,
        to_block: Option<u64>,
        use_copy_command: bool,
    ) -> anyhow::Result<()> {
        const BATCH_SIZE: usize = 1000;

        let to_block = if let Some(block) = to_block {
            block
        } else {
            self.hypersync_client.current_block().await?
        };
        let total_blocks = to_block.saturating_sub(from_block) + 1;
        log::debug!(
            "Syncing blocks from {} to {} (total: {} blocks)",
            from_block.separate_with_commas(),
            to_block.separate_with_commas(),
            total_blocks.separate_with_commas()
        );

        let blocks_stream = self
            .hypersync_client
            .try_request_blocks_stream(from_block, Some(to_block));

        tokio::pin!(blocks_stream);

        let mut metrics = BlockchainSyncReporter::new(
            BlockchainSyncReportItems::Blocks,
            from_block,
            total_blocks,
            BLOCKS_PROCESS_IN_SYNC_REPORT,
        );

        let mut batch: Vec<Block> = Vec::with_capacity(BATCH_SIZE);

        let cancellation_token = self.cancellation_token.clone();
        let sync_result = tokio::select! {
            () = cancellation_token.cancelled() => {
                log::debug!("Block sync cancelled");
                Err(anyhow::anyhow!("Sync cancelled"))
            }
            result = async {
                while let Some(block) = blocks_stream.next().await {
                    let block = block?;
                    let block_number = block.number;
                    if self.cache.get_block_timestamp(block_number).is_some() {
                        continue;
                    }
                    batch.push(block);

                    // Process batch when full or last block
                    if batch.len() >= BATCH_SIZE || block_number >= to_block {
                        let batch_size = batch.len();

                        self.cache.add_blocks_batch(batch, use_copy_command).await?;
                        metrics.update(batch_size);

                        // Re-initialize batch vector
                        batch = Vec::with_capacity(BATCH_SIZE);
                    }

                    // Log progress if needed
                    if metrics.should_log_progress(block_number, to_block) {
                        metrics.log_progress(block_number);
                    }
                }

                // Process any remaining blocks
                if !batch.is_empty() {
                    let batch_size = batch.len();
                    self.cache.add_blocks_batch(batch, use_copy_command).await?;
                    metrics.update(batch_size);
                }

                metrics.log_final_stats();
                Ok(())
            } => result
        };

        sync_result?;

        Ok(())
    }

    /// Synchronizes all events for a specific pool within the given block range.
    ///
    /// # Errors
    ///
    /// Returns an error if event syncing, parsing, or database operations fail.
    pub async fn sync_pool_events(
        &mut self,
        dex: &DexType,
        pool_identifier: PoolIdentifier,
        from_block: Option<u64>,
        to_block: Option<u64>,
        reset: bool,
    ) -> anyhow::Result<()> {
        const EVENT_BATCH_SIZE: usize = 20000;

        let pool: SharedPool = Arc::clone(self.get_pool(&pool_identifier)?);
        let pool_display = pool.to_full_spec_string();
        let from_block = from_block.unwrap_or(pool.creation_block);
        // Extract address for blockchain queries
        let pool_address = &pool.address;

        let dex_extended = self.get_dex_extended(dex)?.clone();
        let event_families = Self::pool_event_families(&dex_extended);
        let sync_state = if reset {
            PoolEventSyncState::default()
        } else {
            self.cache
                .get_pool_event_sync_state(dex, &pool_identifier)
                .await?
        };

        let to_block = match to_block {
            Some(block) => block,
            None => self.hypersync_client.current_block().await?,
        };

        if from_block > to_block {
            log::debug!(
                "D {} Pool '{}' requested event range {} to {} is empty, skipping sync",
                dex,
                pool_display,
                from_block.separate_with_commas(),
                to_block.separate_with_commas(),
            );
            return Ok(());
        }

        let sync_ranges =
            Self::pool_event_sync_ranges(&event_families, &sync_state, from_block, to_block);
        let inherited_event_family_names = event_families
            .iter()
            .filter(|family| {
                sync_state.version == POOL_EVENT_SYNC_VERSION_LEGACY
                    && family.introduced_version == POOL_EVENT_SYNC_VERSION_LEGACY
                    && !sync_state
                        .family_blocks
                        .iter()
                        .any(|(name, _)| name == family.name)
            })
            .map(|family| family.name)
            .collect::<Vec<_>>();

        let Some(sync_range) = sync_ranges.first().cloned() else {
            if sync_state.version < POOL_EVENT_SYNC_VERSION {
                if let Some(last_full_sync_block) = sync_state.last_full_sync_block {
                    self.cache
                        .update_pool_event_sync(
                            dex,
                            &pool_identifier,
                            &inherited_event_family_names,
                            last_full_sync_block,
                            None,
                        )
                        .await?;
                }
                self.cache
                    .update_pool_event_sync(
                        dex,
                        &pool_identifier,
                        &[],
                        to_block,
                        Some(POOL_EVENT_SYNC_VERSION),
                    )
                    .await?;
            }

            log::debug!(
                "D {} Pool '{}' event families already synced to block {}, skipping sync",
                dex,
                pool_display,
                to_block.separate_with_commas()
            );
            return Ok(());
        };
        let has_more_ranges = sync_ranges.len() > 1;

        // Query table max blocks to detect last blocks to use batch insert before that, then COPY command.
        let last_block_across_pool_events_table = self
            .cache
            .get_pool_event_tables_last_block(&pool_identifier)
            .await?;

        let effective_from_block = sync_range.from_block;
        let event_family_names = sync_range
            .families
            .iter()
            .map(|family| family.name)
            .collect::<Vec<_>>();
        let total_blocks = to_block.saturating_sub(effective_from_block) + 1;
        log::debug!(
            "Syncing Pool: '{}' event families {:?} from {} to {} (total: {} blocks)",
            pool_display,
            event_family_names,
            effective_from_block.separate_with_commas(),
            to_block.separate_with_commas(),
            total_blocks.separate_with_commas(),
        );

        let mut metrics = BlockchainSyncReporter::new(
            BlockchainSyncReportItems::PoolEvents,
            effective_from_block,
            total_blocks,
            BLOCKS_PROCESS_IN_SYNC_REPORT,
        );
        let swap_event_signature = dex_extended.swap_created_event.as_ref();
        let mint_event_signature = dex_extended.mint_created_event.as_ref();
        let burn_event_signature = dex_extended.burn_created_event.as_ref();
        let collect_event_signature = dex_extended.collect_created_event.as_ref();
        let flash_event_signature = dex_extended.flash_created_event.as_ref();
        let protocol_update_event_signature = dex_extended.fee_protocol_update_event.as_ref();
        let protocol_collect_event_signature = dex_extended.fee_protocol_collect_event.as_ref();
        let initialize_event_signature: Option<&str> =
            dex_extended.initialize_event.as_ref().map(|s| s.as_ref());

        // Pre-decode event signatures to bytes for efficient comparison
        let swap_sig_bytes = hex::decode(
            swap_event_signature
                .strip_prefix("0x")
                .unwrap_or(swap_event_signature),
        )?;
        let mint_sig_bytes = hex::decode(
            mint_event_signature
                .strip_prefix("0x")
                .unwrap_or(mint_event_signature),
        )?;
        let burn_sig_bytes = hex::decode(
            burn_event_signature
                .strip_prefix("0x")
                .unwrap_or(burn_event_signature),
        )?;
        let collect_sig_bytes = hex::decode(
            collect_event_signature
                .strip_prefix("0x")
                .unwrap_or(collect_event_signature),
        )?;
        let flash_sig_bytes = flash_event_signature
            .map(|s| hex::decode(s.strip_prefix("0x").unwrap_or(s)).unwrap_or_default());
        let protocol_update_sig_bytes = protocol_update_event_signature
            .map(|s| hex::decode(s.strip_prefix("0x").unwrap_or(s)).unwrap_or_default());
        let protocol_collect_sig_bytes = protocol_collect_event_signature
            .map(|s| hex::decode(s.strip_prefix("0x").unwrap_or(s)).unwrap_or_default());
        let initialize_sig_bytes = initialize_event_signature
            .map(|s| hex::decode(s.strip_prefix("0x").unwrap_or(s)).unwrap_or_default());

        let event_signatures = sync_range
            .families
            .iter()
            .map(|family| family.signature.as_str())
            .collect();

        let pool_events_stream = self.hypersync_client.try_request_contract_events_stream(
            effective_from_block,
            Some(to_block),
            pool_address,
            event_signatures,
        );
        tokio::pin!(pool_events_stream);

        let mut last_block_saved = effective_from_block;
        let mut blocks_processed = 0;

        let mut block_batch: Vec<Block> = Vec::with_capacity(POOL_EVENT_BLOCK_BATCH_SIZE);
        let mut swap_batch: Vec<PoolSwap> = Vec::with_capacity(EVENT_BATCH_SIZE);
        let mut liquidity_batch: Vec<PoolLiquidityUpdate> = Vec::with_capacity(EVENT_BATCH_SIZE);
        let mut collect_batch: Vec<PoolFeeCollect> = Vec::with_capacity(EVENT_BATCH_SIZE);
        let mut protocol_update_batch: Vec<PoolFeeProtocolUpdate> =
            Vec::with_capacity(EVENT_BATCH_SIZE);
        let mut protocol_collect_batch: Vec<PoolFeeProtocolCollect> =
            Vec::with_capacity(EVENT_BATCH_SIZE);
        let mut flash_batch: Vec<PoolFlash> = Vec::with_capacity(EVENT_BATCH_SIZE);

        // Track when we've moved beyond stale data and can use COPY
        let mut beyond_stale_data = last_block_across_pool_events_table
            .is_none_or(|tables_max| effective_from_block > tables_max);

        let cancellation_token = self.cancellation_token.clone();
        let sync_result = tokio::select! {
            () = cancellation_token.cancelled() => {
                log::debug!("Pool event sync cancelled");
                Err(anyhow::anyhow!("Sync cancelled"))
            }
            result = async {
                while let Some(item) = pool_events_stream.next().await {
                    let log = match item? {
                        PoolEventStreamItem::Block(block) => {
                            Self::record_pool_event_block(&mut self.cache, block, &mut block_batch).await?;
                            continue;
                        }
                        PoolEventStreamItem::Log(log) => log,
                    };
                    Self::flush_pool_event_blocks(&mut self.cache, &mut block_batch).await?;
                    let block_number = extract_block_number(&log)?;
                    blocks_processed += block_number - last_block_saved;
                    last_block_saved = block_number;

                    let event_sig_bytes = extract_event_signature_bytes(&log)?;
            if event_sig_bytes == swap_sig_bytes.as_slice() {
                let swap_event = dex_extended.parse_swap_event_hypersync(&log)?;
                let swap = self
                    .process_pool_swap_event(&swap_event, &pool)
                    .with_context(|| {
                        format!("failed to process swap event at block {}", swap_event.block_number)
                    })?;
                swap_batch.push(swap);
            } else if event_sig_bytes == mint_sig_bytes.as_slice() {
                let mint_event = dex_extended.parse_mint_event_hypersync(&log)?;
                let liquidity_update = self
                    .process_pool_mint_event(&mint_event, &pool, &dex_extended)
                    .with_context(|| {
                        format!("failed to process mint event at block {}", mint_event.block_number)
                    })?;
                liquidity_batch.push(liquidity_update);
            } else if event_sig_bytes == burn_sig_bytes.as_slice() {
                let burn_event = dex_extended.parse_burn_event_hypersync(&log)?;
                let liquidity_update = self
                    .process_pool_burn_event(&burn_event, &pool, &dex_extended)
                    .with_context(|| {
                        format!("failed to process burn event at block {}", burn_event.block_number)
                    })?;
                liquidity_batch.push(liquidity_update);
            } else if event_sig_bytes == collect_sig_bytes.as_slice() {
                let collect_event = dex_extended.parse_collect_event_hypersync(&log)?;
                let fee_collect = self
                    .process_pool_collect_event(&collect_event, &pool, &dex_extended)
                    .with_context(|| {
                        format!(
                            "failed to process collect event at block {}",
                            collect_event.block_number
                        )
                    })?;
                collect_batch.push(fee_collect);
            } else if initialize_sig_bytes.as_ref().is_some_and(|sig| sig.as_slice() == event_sig_bytes) {
                let initialize_event = dex_extended.parse_initialize_event_hypersync(&log)?;
                self.cache
                    .update_pool_initialize_price_tick(&initialize_event)
                    .await?;
            } else if protocol_update_sig_bytes.as_ref().is_some_and(|sig| sig.as_slice() == event_sig_bytes) {
                let fee_protocol_update_event = dex_extended.parse_fee_protocol_update_event_hypersync(&log)?;
                let update = self
                    .process_pool_fee_protocol_update_event(&fee_protocol_update_event, &pool)
                    .with_context(|| {
                        format!(
                            "failed to process SetFeeProtocol event at block {}",
                            fee_protocol_update_event.block_number
                        )
                    })?;
                protocol_update_batch.push(update);
            } else if protocol_collect_sig_bytes.as_ref().is_some_and(|sig| sig.as_slice() == event_sig_bytes) {
                let fee_protocol_collect_event = dex_extended.parse_fee_protocol_collect_event_hypersync(&log)?;
                let collect = self
                    .process_pool_fee_protocol_collect_event(&fee_protocol_collect_event, &pool)
                    .with_context(|| {
                        format!(
                            "failed to process CollectProtocol event at block {}",
                            fee_protocol_collect_event.block_number
                        )
                    })?;
                protocol_collect_batch.push(collect);
            } else if flash_sig_bytes.as_ref().is_some_and(|sig| sig.as_slice() == event_sig_bytes) {
                let parse_fn = dex_extended
                    .parse_flash_event_hypersync_fn
                    .context("missing flash event parser")?;
                let flash_event = parse_fn(Arc::clone(&dex_extended.dex), &log)
                    .context("failed to parse flash event")?;
                let flash = self
                    .process_pool_flash_event(&flash_event, &pool)
                    .with_context(|| {
                        format!("failed to process flash event at block {}", flash_event.block_number)
                    })?;
                flash_batch.push(flash);
            } else {
                let event_signature = hex::encode(event_sig_bytes);
                anyhow::bail!("unexpected event signature {event_signature} for log {log:?}");
            }

            // Check if we've moved beyond stale data (transition point for strategy change)
            if !beyond_stale_data
                && last_block_across_pool_events_table
                    .is_some_and(|table_max| block_number > table_max)
            {
                log::debug!(
                    "Crossed beyond stale data at block {block_number} - flushing current batches with ON CONFLICT, then switching to COPY"
                );

                // Flush all batches with ON CONFLICT to handle any remaining duplicates
                self.flush_event_batches(
                    EVENT_BATCH_SIZE,
                    &mut block_batch,
                    &mut swap_batch,
                    &mut liquidity_batch,
                    &mut collect_batch,
                    &mut protocol_update_batch,
                    &mut protocol_collect_batch,
                    &mut flash_batch,
                    false,
                    true,
                )
                .await?;

                beyond_stale_data = true;
                log::debug!("Switched to COPY mode - future batches will use COPY command");
            } else {
                // Process batches when they reach batch size
                self.flush_event_batches(
                    EVENT_BATCH_SIZE,
                    &mut block_batch,
                    &mut swap_batch,
                    &mut liquidity_batch,
                    &mut collect_batch,
                    &mut protocol_update_batch,
                    &mut protocol_collect_batch,
                    &mut flash_batch,
                    false, // TODO temporary dont use copy command
                    false,
                )
                .await?;
            }

            metrics.update(blocks_processed as usize);
            blocks_processed = 0;

            // Log progress if needed
            if metrics.should_log_progress(block_number, to_block) {
                metrics.log_progress(block_number);
                self.flush_event_batches(
                    EVENT_BATCH_SIZE,
                    &mut block_batch,
                    &mut swap_batch,
                    &mut liquidity_batch,
                    &mut collect_batch,
                    &mut protocol_update_batch,
                    &mut protocol_collect_batch,
                    &mut flash_batch,
                    false,
                    true,
                )
                .await?;

                if let Some(checkpoint_block) =
                    Self::completed_pool_event_checkpoint(block_number, effective_from_block)
                {
                    self.cache
                        .update_pool_event_sync(
                            dex,
                            &pool_identifier,
                            &event_family_names,
                            checkpoint_block,
                            None,
                        )
                        .await?;
                }
            }
        }

        self.flush_event_batches(
            EVENT_BATCH_SIZE,
            &mut block_batch,
            &mut swap_batch,
            &mut liquidity_batch,
            &mut collect_batch,
            &mut protocol_update_batch,
            &mut protocol_collect_batch,
            &mut flash_batch,
            false,
            true,
        )
        .await?;

        metrics.log_final_stats();
        self.cache
            .update_pool_event_sync(
                dex,
                &pool_identifier,
                &event_family_names,
                to_block,
                None,
            )
            .await?;

        log::debug!(
            "Successfully synced Dex '{}' Pool '{}' event families {:?} up to block {}",
            dex,
            pool_display,
            event_family_names,
            to_block.separate_with_commas()
        );
                Ok(())
            } => result
        };

        sync_result?;

        if has_more_ranges {
            return Box::pin(self.sync_pool_events(
                dex,
                pool_identifier,
                Some(from_block),
                Some(to_block),
                false,
            ))
            .await;
        }

        if let Some(last_full_sync_block) = sync_state.last_full_sync_block {
            self.cache
                .update_pool_event_sync(
                    dex,
                    &pool_identifier,
                    &inherited_event_family_names,
                    last_full_sync_block,
                    None,
                )
                .await?;
        }
        self.cache
            .update_pool_event_sync(
                dex,
                &pool_identifier,
                &[],
                to_block,
                Some(POOL_EVENT_SYNC_VERSION),
            )
            .await?;

        Ok(())
    }

    fn pool_event_families(dex: &DexExtended) -> Vec<PoolEventFamily> {
        let mut families = vec![
            PoolEventFamily {
                name: "swap",
                signature: dex.swap_created_event.to_string(),
                introduced_version: POOL_EVENT_SYNC_VERSION_LEGACY,
            },
            PoolEventFamily {
                name: "mint",
                signature: dex.mint_created_event.to_string(),
                introduced_version: POOL_EVENT_SYNC_VERSION_LEGACY,
            },
            PoolEventFamily {
                name: "burn",
                signature: dex.burn_created_event.to_string(),
                introduced_version: POOL_EVENT_SYNC_VERSION_LEGACY,
            },
            PoolEventFamily {
                name: "collect",
                signature: dex.collect_created_event.to_string(),
                introduced_version: POOL_EVENT_SYNC_VERSION_LEGACY,
            },
        ];

        if let Some(signature) = &dex.initialize_event {
            families.push(PoolEventFamily {
                name: "initialize",
                signature: signature.to_string(),
                introduced_version: POOL_EVENT_SYNC_VERSION_LEGACY,
            });
        }

        if let Some(signature) = &dex.flash_created_event {
            families.push(PoolEventFamily {
                name: "flash",
                signature: signature.to_string(),
                introduced_version: POOL_EVENT_SYNC_VERSION_LEGACY,
            });
        }

        if let Some(signature) = &dex.fee_protocol_update_event {
            families.push(PoolEventFamily {
                name: "fee_protocol_update",
                signature: signature.to_string(),
                introduced_version: POOL_EVENT_SYNC_VERSION_PROTOCOL_FEE,
            });
        }

        if let Some(signature) = &dex.fee_protocol_collect_event {
            families.push(PoolEventFamily {
                name: "fee_protocol_collect",
                signature: signature.to_string(),
                introduced_version: POOL_EVENT_SYNC_VERSION_PROTOCOL_FEE,
            });
        }

        families
    }

    fn pool_event_sync_ranges(
        families: &[PoolEventFamily],
        state: &PoolEventSyncState,
        from_block: u64,
        to_block: u64,
    ) -> Vec<PoolEventSyncRange> {
        let mut grouped = BTreeMap::<u64, Vec<PoolEventFamily>>::new();

        for family in families {
            let explicit_checkpoint = state
                .family_blocks
                .iter()
                .find_map(|(name, block)| (name == family.name).then_some(*block));
            let legacy_checkpoint = (state.version == POOL_EVENT_SYNC_VERSION_LEGACY
                && family.introduced_version == POOL_EVENT_SYNC_VERSION_LEGACY)
                .then_some(state.last_full_sync_block)
                .flatten();
            let family_from_block = explicit_checkpoint
                .or(legacy_checkpoint)
                .map_or(from_block, |block| max(from_block, block.saturating_add(1)));

            if family_from_block <= to_block {
                grouped
                    .entry(family_from_block)
                    .or_default()
                    .push(family.clone());
            }
        }

        grouped
            .into_iter()
            .map(|(from_block, families)| PoolEventSyncRange {
                from_block,
                families,
            })
            .collect()
    }

    #[expect(clippy::too_many_arguments)]
    async fn flush_event_batches(
        &mut self,
        event_batch_size: usize,
        block_batch: &mut Vec<Block>,
        swap_batch: &mut Vec<PoolSwap>,
        liquidity_batch: &mut Vec<PoolLiquidityUpdate>,
        collect_batch: &mut Vec<PoolFeeCollect>,
        protocol_update_batch: &mut Vec<PoolFeeProtocolUpdate>,
        protocol_collect_batch: &mut Vec<PoolFeeProtocolCollect>,
        flash_batch: &mut Vec<PoolFlash>,
        use_copy_command: bool,
        force_flush_all: bool,
    ) -> anyhow::Result<()> {
        let should_flush_swaps =
            (force_flush_all || swap_batch.len() >= event_batch_size) && !swap_batch.is_empty();
        let should_flush_liquidity = (force_flush_all || liquidity_batch.len() >= event_batch_size)
            && !liquidity_batch.is_empty();
        let should_flush_collects = (force_flush_all || collect_batch.len() >= event_batch_size)
            && !collect_batch.is_empty();
        let should_flush_protocol_update = (force_flush_all
            || protocol_update_batch.len() >= event_batch_size)
            && !protocol_update_batch.is_empty();
        let should_flush_protocol_collect = (force_flush_all
            || protocol_collect_batch.len() >= event_batch_size)
            && !protocol_collect_batch.is_empty();
        let should_flush_flash =
            (force_flush_all || flash_batch.len() >= event_batch_size) && !flash_batch.is_empty();
        if force_flush_all
            || should_flush_swaps
            || should_flush_liquidity
            || should_flush_collects
            || should_flush_protocol_update
            || should_flush_protocol_collect
            || should_flush_flash
        {
            Self::flush_pool_event_blocks(&mut self.cache, block_batch).await?;
        }

        if should_flush_swaps {
            self.cache
                .add_pool_swaps_batch(swap_batch, use_copy_command)
                .await?;
            swap_batch.clear();
        }

        if should_flush_liquidity {
            self.cache
                .add_pool_liquidity_updates_batch(liquidity_batch, use_copy_command)
                .await?;
            liquidity_batch.clear();
        }

        if should_flush_collects {
            self.cache
                .add_pool_fee_collects_batch(collect_batch, use_copy_command)
                .await?;
            collect_batch.clear();
        }

        if should_flush_protocol_update {
            self.cache
                .add_pool_fee_protocol_updates_batch(protocol_update_batch)
                .await?;
            protocol_update_batch.clear();
        }

        if should_flush_protocol_collect {
            self.cache
                .add_pool_fee_protocol_collect_batch(protocol_collect_batch)
                .await?;
            protocol_collect_batch.clear();
        }

        if should_flush_flash {
            self.cache.add_pool_flash_batch(flash_batch).await?;
            flash_batch.clear();
        }
        Ok(())
    }

    async fn record_pool_event_block(
        cache: &mut BlockchainCache,
        block: Block,
        block_batch: &mut Vec<Block>,
    ) -> anyhow::Result<()> {
        block_batch.push(block);
        if block_batch.len() >= POOL_EVENT_BLOCK_BATCH_SIZE {
            Self::flush_pool_event_blocks(cache, block_batch).await?;
        }
        Ok(())
    }

    async fn flush_pool_event_blocks(
        cache: &mut BlockchainCache,
        block_batch: &mut Vec<Block>,
    ) -> anyhow::Result<()> {
        if block_batch.is_empty() {
            return Ok(());
        }

        cache
            .add_pool_event_blocks_batch(std::mem::take(block_batch))
            .await
    }

    fn completed_pool_event_checkpoint(
        block_number: u64,
        effective_from_block: u64,
    ) -> Option<u64> {
        let checkpoint_block = block_number.checked_sub(1)?;
        (checkpoint_block >= effective_from_block).then_some(checkpoint_block)
    }

    /// Processes a swap event and converts it to a pool swap.
    ///
    /// Trade-info computation can fail for degenerate MIN/MAX-tick swaps on near-zero-liquidity
    /// pools, whose spot price overflows the price representation. Such failures are non-fatal: the
    /// swap is kept with empty trade-info so an otherwise-valid event does not abort the pool sync.
    ///
    /// # Errors
    ///
    /// Returns an error if the swap event's block timestamp or cached block hash
    /// is missing from the cache, or if its observed block hash does not match
    /// the cached hash.
    pub fn process_pool_swap_event(
        &self,
        swap_event: &SwapEvent,
        pool: &SharedPool,
    ) -> anyhow::Result<PoolSwap> {
        let timestamp = self
            .cache
            .get_block_timestamp(swap_event.block_number)
            .copied()
            .context("missing block timestamp for swap event")?;
        let mut swap = swap_event.to_pool_swap(
            Arc::clone(&self.chain),
            pool.instrument_id,
            pool.pool_identifier,
            timestamp,
        );
        swap.block_hash = Some(self.observed_block_hash(
            swap_event.block_number,
            swap_event.block_hash,
            "swap",
        )?);

        // Keep the swap and leave price metadata empty rather than aborting the pool sync
        if let Err(e) = swap.calculate_trade_info(&pool.token0, &pool.token1, None) {
            log::debug!(
                "Skipping trade info for swap at block {} on pool {}: {e}",
                swap_event.block_number,
                pool.instrument_id,
            );
        }

        Ok(swap)
    }

    /// Processes a mint event (liquidity addition) and converts it to a `PoolLiquidityUpdate`.
    ///
    /// # Errors
    ///
    /// Returns an error if mint event processing fails or if the liquidity update creation fails.
    pub fn process_pool_mint_event(
        &self,
        mint_event: &MintEvent,
        pool: &SharedPool,
        dex_extended: &DexExtended,
    ) -> anyhow::Result<PoolLiquidityUpdate> {
        let timestamp = self
            .cache
            .get_block_timestamp(mint_event.block_number)
            .copied()
            .context("missing block timestamp for mint event")?;

        let mut liquidity_update = mint_event.to_pool_liquidity_update(
            Arc::clone(&self.chain),
            Arc::clone(&dex_extended.dex),
            pool.instrument_id,
            timestamp,
        );
        liquidity_update.block_hash = Some(self.observed_block_hash(
            mint_event.block_number,
            mint_event.block_hash,
            "mint",
        )?);

        // self.cache.add_liquidity_update(&liquidity_update).await?;

        Ok(liquidity_update)
    }

    /// Processes a burn event (liquidity removal) and converts it to a `PoolLiquidityUpdate`.
    /// Processes a pool burn event and converts it to a liquidity update.
    ///
    /// # Errors
    ///
    /// Returns an error if the burn event processing fails or if the liquidity update creation fails.
    pub fn process_pool_burn_event(
        &self,
        burn_event: &BurnEvent,
        pool: &SharedPool,
        dex_extended: &DexExtended,
    ) -> anyhow::Result<PoolLiquidityUpdate> {
        let timestamp = self
            .cache
            .get_block_timestamp(burn_event.block_number)
            .copied()
            .context("missing block timestamp for burn event")?;

        let mut liquidity_update = burn_event.to_pool_liquidity_update(
            Arc::clone(&self.chain),
            Arc::clone(&dex_extended.dex),
            pool.instrument_id,
            pool.pool_identifier,
            timestamp,
        );
        liquidity_update.block_hash = Some(self.observed_block_hash(
            burn_event.block_number,
            burn_event.block_hash,
            "burn",
        )?);

        // self.cache.add_liquidity_update(&liquidity_update).await?;

        Ok(liquidity_update)
    }

    /// Processes a pool collect event and converts it to a fee collection.
    ///
    /// # Errors
    ///
    /// Returns an error if the collect event processing fails or if the fee collection creation fails.
    pub fn process_pool_collect_event(
        &self,
        collect_event: &CollectEvent,
        pool: &SharedPool,
        dex_extended: &DexExtended,
    ) -> anyhow::Result<PoolFeeCollect> {
        let timestamp = self
            .cache
            .get_block_timestamp(collect_event.block_number)
            .copied()
            .context("missing block timestamp for collect event")?;

        let mut fee_collect = collect_event.to_pool_fee_collect(
            Arc::clone(&self.chain),
            Arc::clone(&dex_extended.dex),
            pool.instrument_id,
            timestamp,
        );
        fee_collect.block_hash = Some(self.observed_block_hash(
            collect_event.block_number,
            collect_event.block_hash,
            "collect",
        )?);

        Ok(fee_collect)
    }

    /// Processes a pool flash event and converts it to a flash loan.
    ///
    /// # Errors
    ///
    /// Returns an error if the flash event processing fails or if the flash loan creation fails.
    pub fn process_pool_flash_event(
        &self,
        flash_event: &FlashEvent,
        pool: &SharedPool,
    ) -> anyhow::Result<PoolFlash> {
        let timestamp = self
            .cache
            .get_block_timestamp(flash_event.block_number)
            .copied()
            .context("missing block timestamp for flash event")?;

        let mut flash =
            flash_event.to_pool_flash(Arc::clone(&self.chain), pool.instrument_id, timestamp);
        flash.block_hash = Some(self.observed_block_hash(
            flash_event.block_number,
            flash_event.block_hash,
            "flash",
        )?);

        Ok(flash)
    }

    /// Processes a `SetFeeProtocol` event and converts it to a pool fee-protocol update.
    ///
    /// # Errors
    ///
    /// Returns an error if the event's block timestamp or cached block hash
    /// is missing from the cache, or if its observed block hash does not match
    /// the cached hash.
    pub fn process_pool_fee_protocol_update_event(
        &self,
        fee_protocol_update_event: &FeeProtocolUpdateEvent,
        pool: &SharedPool,
    ) -> anyhow::Result<PoolFeeProtocolUpdate> {
        let timestamp = self
            .cache
            .get_block_timestamp(fee_protocol_update_event.block_number)
            .copied()
            .context("missing block timestamp for SetFeeProtocol event")?;

        let mut update = fee_protocol_update_event.to_pool_fee_protocol_update(
            Arc::clone(&self.chain),
            pool.instrument_id,
            timestamp,
        );
        update.block_hash = Some(self.observed_block_hash(
            fee_protocol_update_event.block_number,
            fee_protocol_update_event.block_hash,
            "SetFeeProtocol",
        )?);

        Ok(update)
    }

    /// Processes a `CollectProtocol` event and converts it to a pool protocol-fee withdrawal.
    ///
    /// # Errors
    ///
    /// Returns an error if the event's block timestamp or cached block hash
    /// is missing from the cache, or if its observed block hash does not match
    /// the cached hash.
    pub fn process_pool_fee_protocol_collect_event(
        &self,
        fee_protocol_collect_event: &FeeProtocolCollectEvent,
        pool: &SharedPool,
    ) -> anyhow::Result<PoolFeeProtocolCollect> {
        let timestamp = self
            .cache
            .get_block_timestamp(fee_protocol_collect_event.block_number)
            .copied()
            .context("missing block timestamp for CollectProtocol event")?;

        let mut collect = fee_protocol_collect_event.to_pool_fee_protocol_collect(
            Arc::clone(&self.chain),
            pool.instrument_id,
            timestamp,
        );
        collect.block_hash = Some(self.observed_block_hash(
            fee_protocol_collect_event.block_number,
            fee_protocol_collect_event.block_hash,
            "CollectProtocol",
        )?);

        Ok(collect)
    }

    fn observed_block_hash(
        &self,
        block_number: u64,
        observed_hash: Option<B256>,
        event: &str,
    ) -> anyhow::Result<String> {
        let cached_hash = self.cache.get_block_hash(block_number).with_context(|| {
            format!("missing block hash for {event} event at block {block_number}")
        })?;

        if !block_hash_matches(observed_hash, cached_hash) {
            anyhow::bail!(
                "block hash mismatch for {event} event at block {block_number}: observed {}, cached {cached_hash}",
                observed_hash.map_or_else(|| "none".to_string(), |hash| hash.to_string())
            );
        }

        Ok(cached_hash.to_string())
    }

    /// Synchronizes all pools and their tokens for a specific DEX within the given block range.
    ///
    /// This method performs a full sync of:
    /// 1. Pool creation events from the DEX factory
    /// 2. Token metadata for all tokens in discovered pools
    /// 3. Pool entities with proper token associations
    ///
    /// # Errors
    ///
    /// Returns an error if syncing pools, tokens, or DEX operations fail.
    pub async fn sync_exchange_pools(
        &mut self,
        dex: &DexType,
        from_block: u64,
        to_block: Option<u64>,
        reset: bool,
    ) -> anyhow::Result<()> {
        let dex_extended = self.get_dex_extended(dex)?.clone();

        let mut service = PoolDiscoveryService::new(
            Arc::clone(&self.chain),
            &mut self.cache,
            &self.tokens,
            &self.hypersync_client,
            self.cancellation_token.clone(),
            self.config.clone(),
        );

        service
            .sync_pools(&dex_extended, from_block, to_block, reset)
            .await?;

        Ok(())
    }

    /// Registers a decentralized exchange for data collection and event monitoring.
    ///
    /// Registration involves:
    /// 1. Adding the DEX to the cache
    /// 2. Loading existing pools for the DEX
    /// 3. Configuring event signatures for subscriptions
    ///
    /// # Errors
    ///
    /// Returns an error if DEX registration, cache operations, or pool loading fails.
    pub async fn register_dex_exchange(&mut self, dex_id: DexType) -> anyhow::Result<()> {
        self.register_dex(dex_id).await?;
        let _ = self.cache.load_pools(&dex_id).await?;
        Ok(())
    }

    /// Registers a decentralized exchange but loads only a single pool into the cache.
    ///
    /// Like [`Self::register_dex_exchange`], but loads just `pool_identifier` instead of the whole
    /// DEX pool set, so per-pool tools (e.g. `analyze-pool`) avoid the full pool-set load. A pool
    /// absent from the cache database is left for the caller's later lookup to report.
    ///
    /// # Errors
    ///
    /// Returns an error if DEX registration or the pool load fails.
    pub async fn register_dex_exchange_for_pool(
        &mut self,
        dex_id: DexType,
        pool_identifier: &PoolIdentifier,
    ) -> anyhow::Result<()> {
        self.register_dex(dex_id).await?;
        let _ = self.cache.load_pool(&dex_id, pool_identifier).await?;
        Ok(())
    }

    /// Registers a DEX in the cache and its event signatures for subscriptions, without loading pools.
    async fn register_dex(&mut self, dex_id: DexType) -> anyhow::Result<()> {
        let Some(dex_extended) = get_dex_extended(self.chain.name, &dex_id) else {
            anyhow::bail!("Unknown DEX {dex_id} on chain {}", self.chain.name);
        };

        log::debug!("Registering DEX {dex_id} on chain {}", self.chain.name);
        self.cache.add_dex(Arc::clone(&dex_extended.dex)).await?;
        self.subscription_manager.register_dex_for_subscriptions(
            dex_id,
            dex_extended.swap_created_event.as_ref(),
            dex_extended.mint_created_event.as_ref(),
            dex_extended.burn_created_event.as_ref(),
            dex_extended.collect_created_event.as_ref(),
            dex_extended.flash_created_event.as_deref(),
        );
        self.subscription_manager.register_dex_fee_protocol_events(
            dex_id,
            dex_extended.fee_protocol_update_event.as_deref(),
            dex_extended.fee_protocol_collect_event.as_deref(),
        );
        Ok(())
    }

    /// Bootstraps a [`PoolProfiler`] with the latest state for a given pool.
    ///
    /// Uses two paths depending on whether the pool has been synced to the database:
    /// - **Never synced**: Streams events from HyperSync, restores from on-chain RPC, returns `(profiler, true)`.
    /// - **Previously synced**: Syncs new events to DB, streams from DB, returns `(profiler, false)`.
    ///
    /// Both paths restore from the latest valid snapshot first (if available), otherwise initialize with pool's initial price.
    ///
    /// # Returns
    ///
    /// - `PoolProfiler`: Hydrated profiler with current pool state
    /// - `bool`: `true` if constructed from RPC (already valid), `false` if from DB (needs validation)
    ///
    /// # Errors
    ///
    /// Returns an error if database is not initialized or event processing fails.
    ///
    /// # Panics
    ///
    /// Panics if the database reference is unavailable.
    pub async fn bootstrap_latest_pool_profiler(
        &mut self,
        pool: &SharedPool,
        to_block: Option<u64>,
    ) -> anyhow::Result<(PoolProfiler, bool)> {
        log::debug!(
            "Bootstrapping latest pool profiler for pool {}",
            pool.address
        );

        if self.cache.database.is_none() {
            anyhow::bail!(
                "Database is not initialized, so we cannot properly bootstrap the latest pool profiler"
            );
        }

        let to_block = match to_block {
            Some(block) => block,
            None => self.hypersync_client.current_block().await?,
        };
        let (mut profiler, from_position) = self
            .seed_pool_profiler_from_latest_snapshot(pool, to_block)
            .await?;

        // If we don't have never synced pool events, proceed with faster
        // construction of pool profiler from hypersync and RPC, where we
        // dont need syncing of pool events and fetching it from database
        if self
            .cache
            .database
            .as_ref()
            .unwrap()
            .get_pool_last_synced_block(self.chain.chain_id, &pool.dex.name, &pool.pool_identifier)
            .await?
            .is_none()
        {
            return self
                .construct_pool_profiler_from_hypersync_rpc(profiler, from_position, to_block)
                .await;
        }

        // Sync the pool events before bootstrapping of pool profiler
        self.sync_pool_events(
            &pool.dex.name,
            pool.pool_identifier,
            None,
            Some(to_block),
            false,
        )
        .await
        .context("failed to sync pool events for snapshot request")?;

        if !profiler.is_initialized {
            if let Some(initial_sqrt_price_x96) = pool.initial_sqrt_price_x96 {
                profiler.initialize(initial_sqrt_price_x96)?;
            } else {
                anyhow::bail!(
                    "Pool is not initialized and it doesn't contain initial price, cannot bootstrap profiler"
                );
            }
        }

        let from_block = from_position
            .as_ref()
            .map_or(profiler.pool.creation_block, |block_position| {
                block_position.number
            });
        let total_blocks = to_block.saturating_sub(from_block) + 1;

        // Enable embedded profiler reporting
        profiler.enable_reporting(from_block, total_blocks, BLOCKS_PROCESS_IN_SYNC_REPORT);

        let mut stream = self.cache.database.as_ref().unwrap().stream_pool_events(
            Arc::clone(&pool.chain),
            Arc::clone(&pool.dex),
            pool.instrument_id,
            pool.pool_identifier,
            from_position.clone(),
            Some(to_block),
        );

        while let Some(result) = stream.next().await {
            match result {
                Ok(event) => {
                    profiler.process(&event)?;
                }
                Err(e) => return Err(e).context("failed to stream pool event from database"),
            }
        }

        profiler.finalize_reporting();

        Ok((profiler, false))
    }

    /// Bootstraps a pool profiler by reading liquidity topology from HyperSync and state from RPC.
    ///
    /// This mode avoids storing the full swap history. It streams Initialize, Mint, Burn, and
    /// fee-protocol updates only, then hydrates the exact target block from the pool contract.
    ///
    /// # Errors
    ///
    /// Returns an error if database is not initialized, event streaming fails, or RPC hydration fails.
    pub async fn bootstrap_pool_profiler_from_rpc_snapshot(
        &mut self,
        pool: &SharedPool,
        to_block: u64,
    ) -> anyhow::Result<(PoolProfiler, bool)> {
        if self.cache.database.is_none() {
            anyhow::bail!(
                "Database is not initialized, so we cannot bootstrap the pool profiler from an RPC snapshot"
            );
        }

        self.construct_pool_profiler_from_hypersync_rpc(
            PoolProfiler::new(Arc::clone(pool)),
            None,
            to_block,
        )
        .await
    }

    /// Advances an RPC-hydrated profiler to a later checkpoint.
    ///
    /// The profiler must come from [`Self::bootstrap_pool_profiler_from_rpc_snapshot`] or an earlier
    /// call to this method. This keeps one command incremental without trusting an unproven stored
    /// snapshot as the topology source.
    ///
    /// # Errors
    ///
    /// Returns an error if the profiler has no RPC snapshot watermark, the target precedes that
    /// watermark, event streaming fails, or RPC hydration fails.
    pub async fn advance_pool_profiler_from_rpc_snapshot(
        &mut self,
        profiler: PoolProfiler,
        to_block: u64,
    ) -> anyhow::Result<(PoolProfiler, bool)> {
        let from_position = profiler.last_processed_event.clone().ok_or_else(|| {
            anyhow::anyhow!("cannot advance an RPC profiler without a snapshot watermark")
        })?;

        if to_block < from_position.number {
            anyhow::bail!(
                "cannot advance RPC profiler from block {} to earlier block {to_block}",
                from_position.number
            );
        }

        self.construct_pool_profiler_from_hypersync_rpc(profiler, Some(from_position), to_block)
            .await
    }

    async fn seed_pool_profiler_from_latest_snapshot(
        &self,
        pool: &SharedPool,
        to_block: u64,
    ) -> anyhow::Result<(PoolProfiler, Option<BlockPosition>)> {
        let mut profiler = PoolProfiler::new(Arc::clone(pool));

        let from_position = match self
            .cache
            .database
            .as_ref()
            .expect("database presence is checked by caller")
            .load_latest_pool_snapshot(
                pool.chain.chain_id,
                &pool.pool_identifier,
                Some(to_block),
                true,
            )
            .await
        {
            Ok(Some(snapshot)) => {
                // Empty snapshots at the pool's creation block are stubs left behind by an
                // earlier bootstrap that bailed before any liquidity events landed. Restoring
                // marks the profiler as initialized, which then conflicts with the Initialize
                // event that hypersync re-emits at the same block. Fall through to a fresh
                // bootstrap rather than trust the stub.
                if snapshot.positions.is_empty()
                    && snapshot.ticks.is_empty()
                    && snapshot.block_position.number == pool.creation_block
                {
                    log::warn!(
                        "Ignoring empty stub snapshot at pool creation block {} for {}; rebuilding from events",
                        snapshot.block_position.number.separate_with_commas(),
                        pool.instrument_id,
                    );
                    None
                } else {
                    log::debug!(
                        "Loaded valid snapshot from block {} which contains {} positions and {} ticks",
                        snapshot.block_position.number.separate_with_commas(),
                        snapshot.positions.len(),
                        snapshot.ticks.len()
                    );
                    let block_position = snapshot.block_position.clone();
                    profiler.restore_from_snapshot(snapshot)?;
                    log::debug!("Restored profiler from snapshot");
                    Some(block_position)
                }
            }
            _ => {
                log::debug!("No valid snapshot found, processing from beginning");
                None
            }
        };

        Ok((profiler, from_position))
    }

    /// Constructs a pool profiler by fetching events directly from HyperSync RPC.
    ///
    /// This method is used when the pool has never been synced to the database. It streams
    /// liquidity events (mints, burns) directly from HyperSync and processes them
    /// to build up the profiler's state in real-time. After processing all events, it
    /// restores the profiler from on-chain state at the target block with the provided ticks and
    /// positions.
    ///
    /// # Returns
    ///
    /// Returns a tuple of:
    /// - `PoolProfiler`: The hydrated profiler with state built from events
    /// - `bool`: Always `true` to indicate the profiler state was valid, and it was constructed from RPC
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Event streaming from HyperSync fails.
    /// - Event parsing or processing fails.
    /// - DEX configuration is invalid.
    async fn construct_pool_profiler_from_hypersync_rpc(
        &mut self,
        mut profiler: PoolProfiler,
        from_position: Option<BlockPosition>,
        to_block: u64,
    ) -> anyhow::Result<(PoolProfiler, bool)> {
        log::debug!("Constructing pool profiler from hypersync stream and RPC target block state");
        let dex_extended = self.get_dex_extended(&profiler.pool.dex.name)?.clone();
        let mint_event_signature = dex_extended.mint_created_event.as_ref();
        let burn_event_signature = dex_extended.burn_created_event.as_ref();
        let initialize_event_signature =
            if let Some(initialize_event) = &dex_extended.initialize_event {
                initialize_event.as_ref()
            } else {
                anyhow::bail!(
                    "DEX {} does not have initialize event set.",
                    profiler.pool.dex.name
                );
            };
        let mint_sig_bytes = hex::decode(
            mint_event_signature
                .strip_prefix("0x")
                .unwrap_or(mint_event_signature),
        )?;
        let burn_sig_bytes = hex::decode(
            burn_event_signature
                .strip_prefix("0x")
                .unwrap_or(burn_event_signature),
        )?;
        let initialize_sig_bytes = hex::decode(
            initialize_event_signature
                .strip_prefix("0x")
                .unwrap_or(initialize_event_signature),
        )?;
        let protocol_update_event_signature = dex_extended.fee_protocol_update_event.as_deref();
        let protocol_update_sig_bytes = protocol_update_event_signature
            .map(|s| hex::decode(s.strip_prefix("0x").unwrap_or(s)).unwrap_or_default());
        let protocol_collect_event_signature = dex_extended.fee_protocol_collect_event.as_deref();
        let protocol_collect_sig_bytes = protocol_collect_event_signature
            .map(|s| hex::decode(s.strip_prefix("0x").unwrap_or(s)).unwrap_or_default());

        let from_block = from_position.map_or(profiler.pool.creation_block, |block_position| {
            block_position.number
        });
        let total_blocks = to_block.saturating_sub(from_block) + 1;

        log::debug!(
            "Bootstrapping pool profiler for pool {} from block {} to {} (total: {} blocks)",
            profiler.pool.address,
            from_block.separate_with_commas(),
            to_block.separate_with_commas(),
            total_blocks.separate_with_commas()
        );

        // Enable embedded profiler reporting
        profiler.enable_reporting(from_block, total_blocks, BLOCKS_PROCESS_IN_SYNC_REPORT);

        let mut event_signatures = vec![
            mint_event_signature,
            burn_event_signature,
            initialize_event_signature,
        ];

        if let Some(event) = protocol_update_event_signature {
            event_signatures.push(event);
        }

        if let Some(event) = protocol_collect_event_signature {
            event_signatures.push(event);
        }

        let pool_events_stream = self.hypersync_client.try_request_contract_events_stream(
            from_block,
            Some(to_block),
            &profiler.pool.address,
            event_signatures,
        );
        tokio::pin!(pool_events_stream);
        let mut block_batch: Vec<Block> = Vec::with_capacity(POOL_EVENT_BLOCK_BATCH_SIZE);

        while let Some(item) = pool_events_stream.next().await {
            let log = match item? {
                PoolEventStreamItem::Block(block) => {
                    Self::record_pool_event_block(&mut self.cache, block, &mut block_batch).await?;
                    continue;
                }
                PoolEventStreamItem::Log(log) => log,
            };

            Self::flush_pool_event_blocks(&mut self.cache, &mut block_batch).await?;
            let event_sig_bytes = extract_event_signature_bytes(&log)?;

            if event_sig_bytes == initialize_sig_bytes {
                if profiler.is_initialized {
                    // Profiler was restored from a snapshot at or after this block; the
                    // initialize state is already in place. Skip the re-init that would
                    // otherwise trip AlreadyInitialized.
                    log::debug!(
                        "Profiler already initialized; skipping Initialize event at block {}",
                        extract_block_number(&log)?.separate_with_commas(),
                    );
                } else {
                    let initialize_event = dex_extended.parse_initialize_event_hypersync(&log)?;
                    profiler.initialize(initialize_event.sqrt_price_x96)?;
                    self.cache
                        .database
                        .as_ref()
                        .unwrap()
                        .update_pool_initial_price_tick(self.chain.chain_id, &initialize_event)
                        .await?;
                }
            } else if event_sig_bytes == mint_sig_bytes {
                let mint_event = dex_extended.parse_mint_event_hypersync(&log)?;
                let liquidity_update = self
                    .process_pool_mint_event(&mint_event, &profiler.pool, &dex_extended)
                    .with_context(|| {
                        format!(
                            "failed to process mint event at block {}",
                            mint_event.block_number
                        )
                    })?;
                profiler.process(&DexPoolData::LiquidityUpdate(liquidity_update))?;
            } else if event_sig_bytes == burn_sig_bytes {
                let burn_event = dex_extended.parse_burn_event_hypersync(&log)?;
                let liquidity_update = self
                    .process_pool_burn_event(&burn_event, &profiler.pool, &dex_extended)
                    .with_context(|| {
                        format!(
                            "failed to process burn event at block {}",
                            burn_event.block_number
                        )
                    })?;
                profiler.process(&DexPoolData::LiquidityUpdate(liquidity_update))?;
            } else if protocol_update_sig_bytes
                .as_ref()
                .is_some_and(|sig| sig.as_slice() == event_sig_bytes)
            {
                let fee_protocol_update_event =
                    dex_extended.parse_fee_protocol_update_event_hypersync(&log)?;
                let update = self
                    .process_pool_fee_protocol_update_event(
                        &fee_protocol_update_event,
                        &profiler.pool,
                    )
                    .with_context(|| {
                        format!(
                            "failed to process SetFeeProtocol event at block {}",
                            fee_protocol_update_event.block_number
                        )
                    })?;
                profiler.process(&DexPoolData::FeeProtocolUpdate(update))?;
            } else if protocol_collect_sig_bytes
                .as_ref()
                .is_some_and(|sig| sig.as_slice() == event_sig_bytes)
            {
                let fee_protocol_collect_event =
                    dex_extended.parse_fee_protocol_collect_event_hypersync(&log)?;
                let collect = self
                    .process_pool_fee_protocol_collect_event(
                        &fee_protocol_collect_event,
                        &profiler.pool,
                    )
                    .with_context(|| {
                        format!(
                            "failed to process CollectProtocol event at block {}",
                            fee_protocol_collect_event.block_number
                        )
                    })?;
                profiler.process(&DexPoolData::FeeProtocolCollect(collect))?;
            } else {
                let event_signature = hex::encode(event_sig_bytes);
                anyhow::bail!(
                    "unexpected event signature in bootstrap_latest_pool_profiler: {event_signature} for log {log:?}"
                );
            }
        }

        Self::flush_pool_event_blocks(&mut self.cache, &mut block_batch).await?;
        profiler.finalize_reporting();

        let snapshot_block_position = self.block_scoped_snapshot_position(to_block).await?;
        let on_chain_snapshot = self
            .get_on_chain_snapshot_at_position(&profiler, snapshot_block_position)
            .await
            .with_context(|| {
                format!(
                    "failed to restore pool {} from RPC snapshot at target block {} with {} ticks and {} positions",
                    profiler.pool.address,
                    to_block.separate_with_commas(),
                    profiler.get_active_tick_values().len().separate_with_commas(),
                    profiler.get_all_position_keys().len().separate_with_commas()
                )
            })?;
        Self::validate_rpc_snapshot_topology(&profiler, &on_chain_snapshot).with_context(|| {
            format!(
                "RPC snapshot topology validation failed for pool {} at block {}",
                profiler.pool.address,
                to_block.separate_with_commas()
            )
        })?;
        profiler.restore_from_snapshot(on_chain_snapshot)?;

        Ok((profiler, true))
    }

    /// Validates a pool profiler's state against on-chain data for accuracy verification.
    ///
    /// This method performs integrity checking by comparing the profiler's internal state
    /// (positions, ticks, liquidity) with the actual on-chain smart contract state. For `UniswapV3`
    /// pools, it fetches current on-chain data and verifies that the profiler's tracked state matches.
    /// Returns [`SnapshotValidation::OnChain`] when the profiler matches on-chain state,
    /// [`SnapshotValidation::Invalid`] when it does not, and [`SnapshotValidation::Replay`] when the
    /// on-chain state could not be fetched (e.g. a non-archive RPC for a historical block); in the
    /// last case the replay-derived snapshot is kept. The resolved state is persisted for the
    /// `OnChain` and `Invalid` outcomes; `Replay` leaves the snapshot at its inserted default so a
    /// transient RPC failure cannot clobber a prior definitive verdict.
    ///
    /// # Errors
    ///
    /// Returns an error if database operations fail when persisting the validation state.
    ///
    /// # Panics
    ///
    /// Panics if the profiler does not have a `last_processed_event` when `already_validated` is true.
    pub async fn check_snapshot_validity(
        &self,
        profiler: &PoolProfiler,
        already_validated: bool,
    ) -> anyhow::Result<SnapshotValidation> {
        let (validation, block_position) = if already_validated {
            // Skip RPC call - profiler was validated during construction from RPC
            log::debug!("Snapshot already validated from RPC, skipping on-chain comparison");
            let last_event = profiler
                .last_processed_event
                .clone()
                .expect("Profiler should have last_processed_event");
            (SnapshotValidation::OnChain, Some(last_event))
        } else {
            // Fetch on-chain state and compare
            match self.get_on_chain_snapshot(profiler).await {
                Ok(on_chain_snapshot) => {
                    log::debug!("Comparing profiler state with on-chain state...");
                    let comparison = compare_pool_profiler_detailed(profiler, &on_chain_snapshot);
                    let validation = if comparison.is_valid_for_snapshot() {
                        if !comparison.is_exact_match() {
                            log::warn!(
                                "Pool profiler snapshot has a non-structural mismatch (sqrt ratio, fee protocol, or protocol fees); accepting snapshot"
                            );
                        }
                        SnapshotValidation::OnChain
                    } else {
                        log::error!(
                            "Pool profiler state does NOT match on-chain smart contract state"
                        );
                        SnapshotValidation::Invalid
                    };
                    (validation, Some(on_chain_snapshot.block_position))
                }
                Err(e) => {
                    log::warn!(
                        "Could not validate snapshot against on-chain state, keeping replay-derived snapshot: {e}"
                    );
                    // RPC could not reach the block. Report any stored verdict so stdout agrees with
                    // a pre-existing on_chain/invalid row; the None block position below skips the
                    // persist step, so a transient failure cannot clobber that verdict.
                    let reported = self
                        .stored_snapshot_validation(profiler)
                        .await?
                        .unwrap_or(SnapshotValidation::Replay);
                    (reported, None)
                }
            }
        };

        if let (Some(block_position), Some(cache_database)) = (block_position, &self.cache.database)
        {
            cache_database
                .set_pool_snapshot_validation_state(
                    profiler.pool.chain.chain_id,
                    &profiler.pool.pool_identifier,
                    block_position.number,
                    block_position.transaction_index,
                    block_position.log_index,
                    validation.as_str(),
                )
                .await?;
            log::debug!(
                "Set pool snapshot validation state to {}",
                validation.as_str()
            );
        }

        Ok(validation)
    }

    /// Reads the persisted [`SnapshotValidation`] for the profiler's current snapshot watermark.
    ///
    /// Returns `None` when no database is configured, the profiler has no processed event, or no
    /// snapshot row exists at that watermark.
    async fn stored_snapshot_validation(
        &self,
        profiler: &PoolProfiler,
    ) -> anyhow::Result<Option<SnapshotValidation>> {
        let (Some(block_position), Some(cache_database)) =
            (profiler.last_processed_event.as_ref(), &self.cache.database)
        else {
            return Ok(None);
        };

        let stored = cache_database
            .get_pool_snapshot_validation_state(
                profiler.pool.chain.chain_id,
                &profiler.pool.pool_identifier,
                block_position.number,
                block_position.transaction_index,
                block_position.log_index,
            )
            .await?;

        Ok(stored.and_then(|token| SnapshotValidation::from_db_token(&token)))
    }

    /// Fetches current on-chain pool state at the last processed block.
    ///
    /// Queries the pool smart contract to retrieve active tick liquidity and position data,
    /// using the profiler's active positions and last processed block number.
    /// Used for profiler state restoration after bootstrapping and validation.
    async fn get_on_chain_snapshot(&self, profiler: &PoolProfiler) -> anyhow::Result<PoolSnapshot> {
        let last_processed_event = Self::last_processed_event_for_on_chain_snapshot(profiler)?;
        self.get_on_chain_snapshot_at_position(profiler, last_processed_event)
            .await
    }

    async fn get_on_chain_snapshot_at_position(
        &self,
        profiler: &PoolProfiler,
        block_position: BlockPosition,
    ) -> anyhow::Result<PoolSnapshot> {
        // PancakeSwap V3 shares the Uniswap V3 pool read ABI except slot0.feeProtocol width.
        if matches!(
            profiler.pool.dex.name,
            DexType::UniswapV3 | DexType::PancakeSwapV3
        ) {
            let fee_protocol_encoding = match profiler.pool.dex.name {
                DexType::PancakeSwapV3 => FeeProtocolEncoding::PancakeSwapV3BasisPoints,
                _ => FeeProtocolEncoding::UniswapV3Packed,
            };
            let timestamp = Self::timestamp_for_on_chain_snapshot(
                profiler,
                self.cache
                    .get_block_timestamp(block_position.number)
                    .copied(),
            )?;
            let on_chain_snapshot = self
                .univ3_pool
                .fetch_snapshot(
                    &profiler.pool.address,
                    profiler.pool.instrument_id,
                    profiler.get_active_tick_values().as_slice(),
                    &profiler.get_all_position_keys(),
                    block_position,
                    timestamp, // ts_event
                    timestamp, // ts_init (same block timestamp)
                    fee_protocol_encoding,
                )
                .await?;

            Ok(on_chain_snapshot)
        } else {
            anyhow::bail!(
                "Fetching on-chain snapshot for Dex protocol {} is not supported yet.",
                profiler.pool.dex.name
            )
        }
    }

    fn validate_rpc_snapshot_topology(
        profiler: &PoolProfiler,
        snapshot: &PoolSnapshot,
    ) -> anyhow::Result<()> {
        let tick_spacing = i32::try_from(
            profiler
                .pool
                .tick_spacing
                .context("pool tick spacing is not set")?,
        )?;
        let expected_positions: AHashMap<_, _> = profiler
            .get_all_positions()
            .into_iter()
            .map(|position| {
                (
                    (position.owner, position.tick_lower, position.tick_upper),
                    position.liquidity,
                )
            })
            .collect();
        let actual_positions: AHashMap<_, _> = snapshot
            .positions
            .iter()
            .map(|position| {
                (
                    (position.owner, position.tick_lower, position.tick_upper),
                    position.liquidity,
                )
            })
            .collect();

        if actual_positions.len() != snapshot.positions.len()
            || actual_positions != expected_positions
        {
            anyhow::bail!(
                "RPC positions do not match the complete HyperSync topology: expected {} positions, received {}",
                expected_positions.len(),
                actual_positions.len()
            );
        }

        let actual_ticks: AHashMap<_, _> = snapshot
            .ticks
            .iter()
            .map(|tick| (tick.value, tick))
            .collect();

        if actual_ticks.len() != snapshot.ticks.len() {
            anyhow::bail!("RPC snapshot contains duplicate ticks");
        }

        let expected_tick_values = profiler.get_active_tick_values();
        if actual_ticks.len() != expected_tick_values.len() {
            anyhow::bail!(
                "RPC ticks do not match the complete HyperSync topology: expected {} ticks, received {}",
                expected_tick_values.len(),
                actual_ticks.len()
            );
        }

        for tick_value in expected_tick_values {
            let expected_tick = profiler
                .get_tick(tick_value)
                .with_context(|| format!("missing replay tick {tick_value}"))?;
            let actual_tick = actual_ticks
                .get(&tick_value)
                .with_context(|| format!("RPC snapshot omitted tick {tick_value}"))?;

            if !actual_tick.initialized
                || actual_tick.liquidity_gross == 0
                || actual_tick.liquidity_gross != expected_tick.liquidity_gross
                || actual_tick.liquidity_net != expected_tick.liquidity_net
            {
                anyhow::bail!(
                    "RPC tick {tick_value} topology mismatch: expected gross={} net={}, received gross={} net={} initialized={}",
                    expected_tick.liquidity_gross,
                    expected_tick.liquidity_net,
                    actual_tick.liquidity_gross,
                    actual_tick.liquidity_net,
                    actual_tick.initialized
                );
            }
        }

        let mut derived_ticks: AHashMap<i32, (u128, i128)> = AHashMap::new();
        let mut active_liquidity = 0_u128;

        for position in &snapshot.positions {
            if position.tick_lower >= position.tick_upper
                || position.tick_lower < PoolTick::MIN_TICK
                || position.tick_upper > PoolTick::MAX_TICK
                || position.tick_lower % tick_spacing != 0
                || position.tick_upper % tick_spacing != 0
            {
                anyhow::bail!(
                    "RPC position {} has invalid tick range [{}, {}) for spacing {tick_spacing}",
                    position.owner,
                    position.tick_lower,
                    position.tick_upper
                );
            }

            if position.liquidity == 0 {
                continue;
            }

            let liquidity_net = i128::try_from(position.liquidity).with_context(|| {
                format!(
                    "RPC position {} liquidity exceeds i128::MAX",
                    position.owner
                )
            })?;
            let lower = derived_ticks.entry(position.tick_lower).or_default();
            lower.0 = lower
                .0
                .checked_add(position.liquidity)
                .context("lower tick liquidity gross overflow")?;
            lower.1 = lower
                .1
                .checked_add(liquidity_net)
                .context("lower tick liquidity net overflow")?;
            let upper = derived_ticks.entry(position.tick_upper).or_default();
            upper.0 = upper
                .0
                .checked_add(position.liquidity)
                .context("upper tick liquidity gross overflow")?;
            upper.1 = upper
                .1
                .checked_sub(liquidity_net)
                .context("upper tick liquidity net underflow")?;

            if position.tick_lower <= snapshot.state.current_tick
                && snapshot.state.current_tick < position.tick_upper
            {
                active_liquidity = active_liquidity
                    .checked_add(position.liquidity)
                    .context("active position liquidity overflow")?;
            }
        }

        if active_liquidity != snapshot.state.liquidity {
            anyhow::bail!(
                "RPC active liquidity mismatch: positions sum to {active_liquidity}, global state reports {}",
                snapshot.state.liquidity
            );
        }

        if derived_ticks.len() != actual_ticks.len() {
            anyhow::bail!(
                "RPC tick topology does not match positions: derived {} ticks, received {}",
                derived_ticks.len(),
                actual_ticks.len()
            );
        }

        for (tick_value, (liquidity_gross, liquidity_net)) in derived_ticks {
            let actual_tick = actual_ticks
                .get(&tick_value)
                .with_context(|| format!("RPC snapshot omitted position boundary {tick_value}"))?;

            if actual_tick.liquidity_gross != liquidity_gross
                || actual_tick.liquidity_net != liquidity_net
            {
                anyhow::bail!(
                    "RPC tick {tick_value} does not match positions: derived gross={liquidity_gross} net={liquidity_net}, received gross={} net={}",
                    actual_tick.liquidity_gross,
                    actual_tick.liquidity_net
                );
            }
        }

        Ok(())
    }

    fn timestamp_for_on_chain_snapshot(
        profiler: &PoolProfiler,
        cached_timestamp: Option<UnixNanos>,
    ) -> anyhow::Result<UnixNanos> {
        cached_timestamp
            .or(profiler.last_processed_ts)
            .context("missing block timestamp for on-chain snapshot")
    }

    fn last_processed_event_for_on_chain_snapshot(
        profiler: &PoolProfiler,
    ) -> anyhow::Result<BlockPosition> {
        profiler.last_processed_event.clone().with_context(|| {
            format!(
                "cannot fetch on-chain snapshot for pool {} without a processed event",
                profiler.pool.address
            )
        })
    }

    async fn block_scoped_snapshot_position(
        &mut self,
        block_number: u64,
    ) -> anyhow::Result<BlockPosition> {
        let blocks_stream = self
            .hypersync_client
            .try_request_blocks_stream(block_number, Some(block_number));
        tokio::pin!(blocks_stream);

        let block =
            blocks_stream.next().await.transpose()?.with_context(|| {
                format!("failed to fetch block {block_number} for RPC snapshot")
            })?;

        let block_position =
            Self::block_scoped_snapshot_position_from_block(&mut self.cache, &block, block_number)?;
        self.cache.add_pool_event_blocks_batch(vec![block]).await?;

        Ok(block_position)
    }

    fn block_scoped_snapshot_position_from_block(
        cache: &mut BlockchainCache,
        block: &Block,
        block_number: u64,
    ) -> anyhow::Result<BlockPosition> {
        if block.number != block_number {
            anyhow::bail!(
                "Fetched block {} while requesting RPC snapshot block {}",
                block.number,
                block_number
            );
        }

        cache.cache_block_metadata(block)?;

        Ok(BlockPosition::new(
            block.number,
            block.hash.clone(),
            BLOCK_SCOPED_SNAPSHOT_INDEX,
            BLOCK_SCOPED_SNAPSHOT_INDEX,
        )
        .with_block_hash(Some(block.hash.clone())))
    }

    /// Replays historical events for a pool to hydrate its profiler state.
    ///
    /// Streams all historical swap, liquidity, and fee collect events from the database
    /// and sends them through the normal data event pipeline to build up pool profiler state.
    ///
    /// # Errors
    ///
    /// Returns an error if database streaming fails or event processing fails.
    pub async fn replay_pool_events(&self, pool: &Pool, dex: &SharedDex) -> anyhow::Result<()> {
        if let Some(database) = &self.cache.database {
            log::debug!(
                "Replaying historical events for pool {} to hydrate profiler",
                pool.instrument_id
            );

            let mut event_stream = database.stream_pool_events(
                Arc::clone(&self.chain),
                Arc::clone(dex),
                pool.instrument_id,
                pool.pool_identifier,
                None,
                None,
            );
            let mut event_count = 0;

            while let Some(event_result) = event_stream.next().await {
                match event_result {
                    Ok(event) => {
                        let data_event = match event {
                            DexPoolData::Swap(swap) => DataEvent::DeFi(DefiData::PoolSwap(swap)),
                            DexPoolData::LiquidityUpdate(update) => {
                                DataEvent::DeFi(DefiData::PoolLiquidityUpdate(update))
                            }
                            DexPoolData::FeeCollect(collect) => {
                                DataEvent::DeFi(DefiData::PoolFeeCollect(collect))
                            }
                            DexPoolData::FeeProtocolUpdate(update) => {
                                DataEvent::DeFi(DefiData::PoolFeeProtocolUpdate(update))
                            }
                            DexPoolData::FeeProtocolCollect(collect) => {
                                DataEvent::DeFi(DefiData::PoolFeeProtocolCollect(collect))
                            }
                            DexPoolData::Flash(flash) => {
                                DataEvent::DeFi(DefiData::PoolFlash(flash))
                            }
                        };
                        self.send_data(data_event);
                        event_count += 1;
                    }
                    Err(e) => {
                        log::error!("Error streaming event for pool {}: {e}", pool.instrument_id);
                    }
                }
            }

            log::debug!(
                "Replayed {event_count} historical events for pool {}",
                pool.instrument_id
            );
        } else {
            log::debug!(
                "No database available, skipping event replay for pool {}",
                pool.instrument_id
            );
        }

        Ok(())
    }

    /// Determines the starting block for syncing operations.
    fn determine_from_block(&self) -> u64 {
        self.config
            .from_block
            .unwrap_or_else(|| self.cache.min_dex_creation_block().unwrap_or(0))
    }

    /// Retrieves extended DEX information for a registered DEX.
    fn get_dex_extended(&self, dex_id: &DexType) -> anyhow::Result<&DexExtended> {
        if !self.cache.get_registered_dexes().contains(dex_id) {
            anyhow::bail!("DEX {dex_id} is not registered in the data client");
        }

        match get_dex_extended(self.chain.name, dex_id) {
            Some(dex) => Ok(dex),
            None => anyhow::bail!("Dex {dex_id} doesn't exist for chain {}", self.chain.name),
        }
    }

    /// Retrieves a pool from the cache by its address.
    ///
    /// # Errors
    ///
    /// Returns an error if the pool is not registered in the cache.
    pub fn get_pool(&self, pool_identifier: &PoolIdentifier) -> anyhow::Result<&SharedPool> {
        match self.cache.get_pool(pool_identifier) {
            Some(pool) => Ok(pool),
            None => anyhow::bail!("Pool {pool_identifier} is not registered"),
        }
    }

    /// Sends a data event to all subscribers through the data channel.
    pub fn send_data(&self, data: DataEvent) {
        if let Some(data_tx) = &self.data_tx {
            log::debug!("Sending {data}");

            if let Err(e) = data_tx.send(data) {
                log::error!("Failed to send data: {e}");
            }
        } else {
            log::error!("No data event channel for sending data");
        }
    }

    /// Disconnects all active connections and cleanup resources.
    ///
    /// This method should be called when shutting down the client to ensure
    /// proper cleanup of network connections and background tasks.
    pub async fn disconnect(&mut self) {
        self.subscription_manager.clear_block_demand();
        self.hypersync_client.disconnect().await;
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use alloy::primitives::{Address, B256, I256, U160, U256, address};
    use nautilus_core::UnixNanos;
    use nautilus_model::defi::{
        Chain, Token,
        pool_analysis::{
            position::PoolPosition,
            snapshot::{PoolAnalytics, PoolState},
        },
    };
    use rstest::rstest;
    use tokio_util::sync::CancellationToken;
    use ustr::Ustr;

    use super::*;

    const WETH_USDT_CREATION_BLOCK: u64 = 12_375_326;

    #[rstest]
    #[case(SnapshotValidation::OnChain, "on_chain", true)]
    #[case(SnapshotValidation::Replay, "replay", true)]
    #[case(SnapshotValidation::Invalid, "invalid", false)]
    fn snapshot_validation_db_token_and_usability(
        #[case] validation: SnapshotValidation,
        #[case] expected_str: &str,
        #[case] expected_usable: bool,
    ) {
        // as_str must match the pool_snapshot.validation_state CHECK values and the JSON contract;
        // is_usable must match the load filter `validation_state <> 'invalid'`.
        assert_eq!(validation.as_str(), expected_str);
        assert_eq!(validation.is_usable(), expected_usable);
        // from_db_token round-trips a stored token back to the enum, so a read-back verdict
        // reports the same state that was persisted.
        assert_eq!(
            SnapshotValidation::from_db_token(expected_str),
            Some(validation)
        );
    }

    #[rstest]
    fn snapshot_validation_from_db_token_rejects_unknown() {
        assert_eq!(SnapshotValidation::from_db_token("bogus"), None);
    }

    #[rstest]
    fn last_processed_event_for_on_chain_snapshot_rejects_unprocessed_profiler() {
        let mut profiler = PoolProfiler::new(weth_usdt_pool());
        profiler
            .initialize(U160::from_str_radix("3cb0adde486484998be0b", 16).unwrap())
            .expect("Known WETH/USDT initial sqrt price should initialize");

        let error = BlockchainDataClientCore::last_processed_event_for_on_chain_snapshot(&profiler)
            .expect_err("unprocessed profiler should not fetch on-chain state");

        assert_eq!(
            error.to_string(),
            format!(
                "cannot fetch on-chain snapshot for pool {} without a processed event",
                profiler.pool.address
            )
        );
    }

    #[rstest]
    fn validate_rpc_snapshot_topology_accepts_consistent_snapshot() {
        let (profiler, snapshot) = rpc_topology_fixture();

        let result = BlockchainDataClientCore::validate_rpc_snapshot_topology(&profiler, &snapshot);

        assert!(result.is_ok());
    }

    #[rstest]
    fn validate_rpc_snapshot_topology_rejects_missing_tick() {
        let (profiler, mut snapshot) = rpc_topology_fixture();
        snapshot.ticks.pop();

        let error = BlockchainDataClientCore::validate_rpc_snapshot_topology(&profiler, &snapshot)
            .unwrap_err();

        assert!(error.to_string().contains("expected 2 ticks, received 1"));
    }

    #[rstest]
    fn validate_rpc_snapshot_topology_rejects_zeroed_position() {
        let (profiler, mut snapshot) = rpc_topology_fixture();
        snapshot.positions[0].liquidity = 0;

        let error = BlockchainDataClientCore::validate_rpc_snapshot_topology(&profiler, &snapshot)
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("RPC positions do not match the complete HyperSync topology")
        );
    }

    #[rstest]
    fn validate_rpc_snapshot_topology_rejects_active_liquidity_mismatch() {
        let (profiler, mut snapshot) = rpc_topology_fixture();
        snapshot.state.liquidity -= 1;

        let error = BlockchainDataClientCore::validate_rpc_snapshot_topology(&profiler, &snapshot)
            .unwrap_err();

        assert!(error.to_string().contains("RPC active liquidity mismatch"));
    }

    #[rstest]
    fn validate_rpc_snapshot_topology_rejects_tick_liquidity_mismatch() {
        let (profiler, mut snapshot) = rpc_topology_fixture();
        snapshot.ticks[0].liquidity_gross -= 1;

        let error = BlockchainDataClientCore::validate_rpc_snapshot_topology(&profiler, &snapshot)
            .unwrap_err();

        assert!(error.to_string().contains("RPC tick -60 topology mismatch"));
    }

    #[rstest]
    fn timestamp_for_on_chain_snapshot_prefers_cached_block_timestamp() {
        let pool = weth_usdt_pool();
        let mut profiler = PoolProfiler::new(pool);
        let cached_ts = UnixNanos::from(1_700_000_001_000_000_000);
        let profiler_ts = UnixNanos::from(1_700_000_000_000_000_000);
        profiler.last_processed_ts = Some(profiler_ts);

        let timestamp =
            BlockchainDataClientCore::timestamp_for_on_chain_snapshot(&profiler, Some(cached_ts))
                .unwrap();

        assert_eq!(timestamp, cached_ts);
    }

    #[rstest]
    fn timestamp_for_on_chain_snapshot_falls_back_to_profiler_timestamp() {
        let pool = weth_usdt_pool();
        let mut profiler = PoolProfiler::new(pool);
        let profiler_ts = UnixNanos::from(1_700_000_000_000_000_000);
        profiler.last_processed_ts = Some(profiler_ts);

        let timestamp =
            BlockchainDataClientCore::timestamp_for_on_chain_snapshot(&profiler, None).unwrap();

        assert_eq!(timestamp, profiler_ts);
    }

    #[rstest]
    fn timestamp_for_on_chain_snapshot_rejects_missing_timestamp() {
        let pool = weth_usdt_pool();
        let profiler = PoolProfiler::new(pool);

        let error = BlockchainDataClientCore::timestamp_for_on_chain_snapshot(&profiler, None)
            .expect_err("missing timestamps should fail");

        assert_eq!(
            error.to_string(),
            "missing block timestamp for on-chain snapshot"
        );
    }

    #[rstest]
    fn block_scoped_snapshot_position_from_block_caches_timestamp_and_uses_sentinel_indexes() {
        let chain = Arc::new(
            Chain::from_chain_id(42161)
                .expect("Arbitrum chain should exist")
                .clone(),
        );
        let mut cache = BlockchainCache::new(chain);
        let timestamp = UnixNanos::from(1_700_000_002_000_000_000);
        let block = test_block(123, timestamp);

        let position = BlockchainDataClientCore::block_scoped_snapshot_position_from_block(
            &mut cache, &block, 123,
        )
        .unwrap();

        assert_eq!(position.number, 123);
        assert_eq!(position.transaction_hash, block.hash);
        assert_eq!(position.transaction_index, BLOCK_SCOPED_SNAPSHOT_INDEX);
        assert_eq!(position.log_index, BLOCK_SCOPED_SNAPSHOT_INDEX);
        assert_eq!(cache.get_block_timestamp(123), Some(&timestamp));
    }

    #[rstest]
    fn block_scoped_snapshot_position_from_block_rejects_mismatched_block() {
        let chain = Arc::new(
            Chain::from_chain_id(42161)
                .expect("Arbitrum chain should exist")
                .clone(),
        );
        let mut cache = BlockchainCache::new(chain);
        let block = test_block(122, UnixNanos::from(1_700_000_002_000_000_000));

        let error = BlockchainDataClientCore::block_scoped_snapshot_position_from_block(
            &mut cache, &block, 123,
        )
        .expect_err("mismatched block should fail");

        assert_eq!(
            error.to_string(),
            "Fetched block 122 while requesting RPC snapshot block 123"
        );
        assert_eq!(cache.get_block_timestamp(122), None);
    }

    #[rstest]
    #[case(100, 50, Some(99))]
    #[case(50, 50, None)]
    #[case(0, 0, None)]
    fn completed_pool_event_checkpoint_excludes_in_flight_block(
        #[case] block_number: u64,
        #[case] effective_from_block: u64,
        #[case] expected: Option<u64>,
    ) {
        let checkpoint = BlockchainDataClientCore::completed_pool_event_checkpoint(
            block_number,
            effective_from_block,
        );

        assert_eq!(checkpoint, expected);
    }

    #[rstest]
    fn pool_event_sync_ranges_preserve_legacy_history_during_new_family_backfill() {
        let families = vec![
            PoolEventFamily {
                name: "swap",
                signature: "swap".to_string(),
                introduced_version: 0,
            },
            PoolEventFamily {
                name: "fee_protocol_update",
                signature: "fee_protocol_update".to_string(),
                introduced_version: 1,
            },
            PoolEventFamily {
                name: "fee_protocol_collect",
                signature: "fee_protocol_collect".to_string(),
                introduced_version: 1,
            },
        ];
        let state = PoolEventSyncState {
            version: 0,
            last_full_sync_block: Some(100),
            family_blocks: Vec::new(),
        };

        let ranges = BlockchainDataClientCore::pool_event_sync_ranges(&families, &state, 10, 110);

        assert_eq!(
            ranges,
            vec![
                PoolEventSyncRange {
                    from_block: 10,
                    families: vec![families[1].clone(), families[2].clone()],
                },
                PoolEventSyncRange {
                    from_block: 101,
                    families: vec![families[0].clone()],
                },
            ]
        );
    }

    #[rstest]
    fn pool_event_sync_ranges_group_families_by_checkpoint() {
        let families = vec![
            PoolEventFamily {
                name: "swap",
                signature: "swap".to_string(),
                introduced_version: 0,
            },
            PoolEventFamily {
                name: "fee_protocol_update",
                signature: "fee_protocol_update".to_string(),
                introduced_version: 1,
            },
            PoolEventFamily {
                name: "fee_protocol_collect",
                signature: "fee_protocol_collect".to_string(),
                introduced_version: 1,
            },
        ];
        let state = PoolEventSyncState {
            version: 1,
            last_full_sync_block: Some(100),
            family_blocks: vec![
                ("fee_protocol_collect".to_string(), 75),
                ("fee_protocol_update".to_string(), 50),
                ("swap".to_string(), 100),
            ],
        };

        let ranges = BlockchainDataClientCore::pool_event_sync_ranges(&families, &state, 10, 100);

        assert_eq!(
            ranges,
            vec![
                PoolEventSyncRange {
                    from_block: 51,
                    families: vec![families[1].clone()],
                },
                PoolEventSyncRange {
                    from_block: 76,
                    families: vec![families[2].clone()],
                },
            ]
        );
    }

    #[rstest]
    fn pool_event_sync_ranges_backfill_future_family_without_schema_migration() {
        let families = vec![
            PoolEventFamily {
                name: "swap",
                signature: "swap".to_string(),
                introduced_version: 0,
            },
            PoolEventFamily {
                name: "future",
                signature: "future".to_string(),
                introduced_version: 2,
            },
        ];
        let state = PoolEventSyncState {
            version: 1,
            last_full_sync_block: Some(100),
            family_blocks: vec![("swap".to_string(), 100)],
        };

        let ranges = BlockchainDataClientCore::pool_event_sync_ranges(&families, &state, 10, 100);

        assert_eq!(
            ranges,
            vec![PoolEventSyncRange {
                from_block: 10,
                families: vec![families[1].clone()],
            }]
        );
    }

    #[tokio::test]
    async fn unflushed_pool_event_block_is_invisible_to_retries() {
        let chain = Arc::new(Chain::from_chain_id(1).unwrap().clone());
        let mut cache = BlockchainCache::new(chain);
        let mut batch = Vec::new();
        let height = 42;
        let hash = B256::repeat_byte(0x42);
        let timestamp = UnixNanos::from(1_700_000_000_000_000_000);
        let block = test_block_with_hash(height, &hash.to_string(), timestamp);

        BlockchainDataClientCore::record_pool_event_block(&mut cache, block.clone(), &mut batch)
            .await
            .unwrap();
        batch.clear();

        assert_eq!(cache.get_block_hash(height), None);
        assert_eq!(cache.get_block_timestamp(height), None);

        BlockchainDataClientCore::record_pool_event_block(&mut cache, block, &mut batch)
            .await
            .unwrap();
        BlockchainDataClientCore::flush_pool_event_blocks(&mut cache, &mut batch)
            .await
            .unwrap();

        assert!(batch.is_empty());
        assert_eq!(cache.get_block_hash(height), Some(hash));
        assert_eq!(cache.get_block_timestamp(height), Some(&timestamp));
    }

    #[rstest]
    fn process_pool_swap_event_rejects_mismatched_block_hash() {
        let Some(mut core) = test_core().expect("test core builds") else {
            return;
        };

        let pool = weth_usdt_pool();
        let block = test_block_with_hash(
            42,
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            UnixNanos::from(1_700_000_000_000_000_000),
        );
        core.cache
            .cache_block_metadata(&block)
            .expect("test block hash must be valid");

        let event = test_swap_event(
            &pool,
            42,
            Some("0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"),
        );
        let error = core
            .process_pool_swap_event(&event, &pool)
            .expect_err("mismatched observed hash should not convert");

        assert_eq!(
            error.to_string(),
            "block hash mismatch for swap event at block 42: observed \
             0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb, cached \
             0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
    }

    #[rstest]
    fn process_pool_swap_event_attaches_matching_block_hash_and_timestamp() {
        let Some(mut core) = test_core().expect("test core builds") else {
            return;
        };

        let pool = weth_usdt_pool();
        let timestamp = UnixNanos::from(1_700_000_000_000_000_001);
        let block = test_block_with_hash(
            42,
            "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            timestamp,
        );
        core.cache
            .cache_block_metadata(&block)
            .expect("test block hash must be valid");

        let event = test_swap_event(
            &pool,
            42,
            Some("0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"),
        );
        let swap = core
            .process_pool_swap_event(&event, &pool)
            .expect("matching observed hash converts");

        assert_eq!(swap.block, 42);
        assert_eq!(
            swap.block_hash,
            Some("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string())
        );
        assert_eq!(swap.ts_event, timestamp);
        assert_eq!(swap.ts_init, timestamp);
    }

    fn weth_usdt_pool() -> SharedPool {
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

    fn rpc_topology_fixture() -> (PoolProfiler, PoolSnapshot) {
        let pool = weth_usdt_pool();
        let owner = Address::ZERO;
        let liquidity = 1_000_u128;
        let state = PoolState {
            current_tick: 0,
            liquidity,
            ..Default::default()
        };
        let position = PoolPosition::new(owner, -60, 60, liquidity as i128);
        let ticks = vec![
            PoolTick::new(
                -60,
                liquidity,
                liquidity as i128,
                U256::ZERO,
                U256::ZERO,
                true,
                0,
            ),
            PoolTick::new(
                60,
                liquidity,
                -(liquidity as i128),
                U256::ZERO,
                U256::ZERO,
                true,
                0,
            ),
        ];
        let timestamp = UnixNanos::from(1_700_000_000_000_000_000);
        let snapshot = PoolSnapshot::new(
            pool.instrument_id,
            state,
            vec![position],
            ticks,
            PoolAnalytics::default(),
            BlockPosition::new(100, "0xabc".to_string(), 0, 0),
            timestamp,
            timestamp,
        );
        let mut profiler = PoolProfiler::new(pool);
        profiler.restore_from_snapshot(snapshot.clone()).unwrap();

        (profiler, snapshot)
    }

    fn test_block(number: u64, timestamp: UnixNanos) -> Block {
        Block::new(
            format!("0x{number:064x}"),
            String::from("0x0"),
            number,
            Ustr::from("0x0000000000000000000000000000000000000000"),
            30_000_000,
            21_000,
            timestamp,
            Some(Blockchain::Arbitrum),
        )
    }

    fn test_block_with_hash(number: u64, hash: &str, timestamp: UnixNanos) -> Block {
        Block::new(
            hash.to_string(),
            String::from("0x0"),
            number,
            Ustr::from("0x0000000000000000000000000000000000000000"),
            30_000_000,
            21_000,
            timestamp,
            Some(Blockchain::Ethereum),
        )
    }

    fn test_core() -> anyhow::Result<Option<BlockchainDataClientCore>> {
        if std::env::var("ENVIO_API_TOKEN").is_err() {
            return Ok(None);
        }

        let chain = Arc::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
        );
        let config = BlockchainDataClientConfig::builder()
            .chain(Arc::clone(&chain))
            .dex_ids(vec![DexType::UniswapV3])
            .http_rpc_url("http://127.0.0.1:9".into())
            .build();
        let core = BlockchainDataClientCore::new(config, None, None, CancellationToken::new())?;

        Ok(Some(core))
    }

    fn fixture_hash(hash: &str) -> B256 {
        B256::from_str(hash).expect("fixture block hash must be valid")
    }

    fn test_swap_event(
        pool: &SharedPool,
        block_number: u64,
        block_hash: Option<&str>,
    ) -> SwapEvent {
        let address = address!("1111111111111111111111111111111111111111");

        SwapEvent::new(
            Arc::clone(&pool.dex),
            pool.pool_identifier,
            block_number,
            block_hash.map(fixture_hash),
            "0xdeadbeef".to_string(),
            0,
            7,
            address,
            address,
            I256::ZERO,
            I256::ZERO,
            U160::ZERO,
            0,
            0,
        )
    }
}
