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

//! Caching layer for blockchain entities and domain objects.
//!
//! This module provides an in-memory cache with optional PostgreSQL persistence for storing
//! and retrieving blockchain-related data such as blocks, tokens, pools, swaps, and other
//! DeFi protocol events.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    str::FromStr,
    sync::Arc,
};

use alloy::primitives::{Address, B256};
use nautilus_core::UnixNanos;
use nautilus_model::defi::{
    Block, DexType, Pool, PoolIdentifier, PoolLiquidityUpdate, PoolSwap, SharedChain, SharedDex,
    SharedPool, Token,
    data::{PoolFeeCollect, PoolFeeProtocolCollect, PoolFeeProtocolUpdate, PoolFlash},
    pool_analysis::snapshot::PoolSnapshot,
};
use sqlx::postgres::PgConnectOptions;

use crate::{
    cache::{
        consistency::CachedBlocksConsistencyStatus,
        database::BlockchainCacheDatabase,
        rows::{ExecutionTransactionRow, PoolRow},
    },
    events::initialize::InitializeEvent,
};

pub mod consistency;
pub mod copy;
pub mod database;
pub mod rows;
pub mod types;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PoolEventSyncState {
    pub version: u32,
    pub last_full_sync_block: Option<u64>,
    pub family_blocks: Vec<(String, u64)>,
}

/// Provides caching functionality for various blockchain domain objects.
#[derive(Debug)]
pub struct BlockchainCache {
    /// The blockchain chain this cache is associated with.
    chain: SharedChain,
    /// Map of block numbers to their corresponding timestamp
    block_timestamps: BTreeMap<u64, UnixNanos>,
    /// Map of block numbers to the hashes observed with those timestamps.
    block_hashes: BTreeMap<u64, B256>,
    /// Map of DEX identifiers to their corresponding DEX objects.
    dexes: HashMap<DexType, SharedDex>,
    /// Map of token addresses to their corresponding `Token` objects.
    tokens: HashMap<Address, Token>,
    /// Cached set of invalid token addresses that failed validation or processing.
    invalid_tokens: HashSet<Address>,
    /// Map of pool identifiers to their corresponding `Pool` objects.
    pools: HashMap<PoolIdentifier, SharedPool>,
    /// Optional database connection for persistent storage.
    pub database: Option<BlockchainCacheDatabase>,
}

impl BlockchainCache {
    /// Creates a new in-memory blockchain cache for the specified chain.
    #[must_use]
    pub fn new(chain: SharedChain) -> Self {
        Self {
            chain,
            dexes: HashMap::new(),
            tokens: HashMap::new(),
            invalid_tokens: HashSet::new(),
            pools: HashMap::new(),
            block_timestamps: BTreeMap::new(),
            block_hashes: BTreeMap::new(),
            database: None,
        }
    }

    /// Returns the highest continuous block number currently cached, if any.
    pub async fn get_cache_block_consistency_status(
        &self,
    ) -> Option<CachedBlocksConsistencyStatus> {
        let database = self.database.as_ref()?;
        database
            .get_block_consistency_status(&self.chain)
            .await
            .map_err(|e| log::error!("Error getting block consistency status: {e}"))
            .ok()
    }

    /// Returns the earliest block number where any DEX in the cache was created on the blockchain.
    #[must_use]
    pub fn min_dex_creation_block(&self) -> Option<u64> {
        self.dexes
            .values()
            .map(|dex| dex.factory_creation_block)
            .min()
    }

    /// Returns the timestamp for the specified block number if it exists in the cache.
    #[must_use]
    pub fn get_block_timestamp(&self, block_number: u64) -> Option<&UnixNanos> {
        self.block_timestamps.get(&block_number)
    }

    /// Returns the observed hash for the specified block number, if cached.
    #[must_use]
    pub fn get_block_hash(&self, block_number: u64) -> Option<B256> {
        self.block_hashes.get(&block_number).copied()
    }

    fn parse_block_hash(hash: &str) -> anyhow::Result<B256> {
        B256::from_str(hash).map_err(|e| anyhow::anyhow!("Invalid block hash {hash}: {e}"))
    }

    /// Records a block timestamp in the in-memory cache without persisting it.
    ///
    /// Used while streaming pool events so event conversion can resolve `ts_event` for blocks
    /// that have not been persisted via [`Self::add_block`].
    pub fn cache_block_timestamp(&mut self, number: u64, timestamp: UnixNanos) {
        self.block_timestamps.insert(number, timestamp);
    }

    /// Records the hash and timestamp observed for one block without persisting it.
    ///
    /// # Errors
    ///
    /// Returns an error if the block hash is not valid 32-byte hex.
    pub fn cache_block_metadata(&mut self, block: &Block) -> anyhow::Result<()> {
        let hash = Self::parse_block_hash(&block.hash)?;
        self.block_timestamps.insert(block.number, block.timestamp);
        self.block_hashes.insert(block.number, hash);
        Ok(())
    }

    /// Initializes the database connection for persistent storage.
    pub async fn initialize_database(&mut self, pg_connect_options: PgConnectOptions) {
        let database = BlockchainCacheDatabase::init(pg_connect_options).await;
        self.database = Some(database);
    }

    /// Returns whether a persistent database is attached to the cache.
    #[must_use]
    pub const fn has_database(&self) -> bool {
        self.database.is_some()
    }

    /// Persists an execution transaction record, failing closed when no database is attached.
    ///
    /// # Errors
    ///
    /// Returns an error if no database is configured or the database operation fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "the parameters mirror the persisted execution transaction fields"
    )]
    pub async fn add_execution_transaction(
        &self,
        chain_id: u32,
        wallet_address: &str,
        nonce: u64,
        transaction_hash: &str,
        purpose: &str,
        status: &str,
        client_order_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let database = self.database.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "No durable store configured; refusing to persist execution transaction"
            )
        })?;

        database
            .add_execution_transaction(
                chain_id,
                wallet_address,
                nonce,
                transaction_hash,
                purpose,
                status,
                client_order_id,
            )
            .await
    }

    /// Migrates the execution transaction table and installs its signer and order uniqueness
    /// constraints, failing closed when no database is attached.
    ///
    /// # Errors
    ///
    /// Returns an error if no database is configured or the database operation fails.
    pub async fn ensure_execution_transaction_schema(&self) -> anyhow::Result<()> {
        let database = self.database.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "No durable store configured; refusing to migrate execution transaction"
            )
        })?;

        database.ensure_execution_transaction_schema().await
    }

    /// Updates the status of a persisted execution transaction record, failing closed when no
    /// database is attached.
    ///
    /// # Errors
    ///
    /// Returns an error if no database is configured or the database operation fails.
    pub async fn update_execution_transaction_status(
        &self,
        chain_id: u32,
        transaction_hash: &str,
        status: &str,
    ) -> anyhow::Result<()> {
        let database = self.database.as_ref().ok_or_else(|| {
            anyhow::anyhow!("No durable store configured; refusing to update execution transaction")
        })?;

        database
            .update_execution_transaction_status(chain_id, transaction_hash, status)
            .await
    }

    /// Loads an execution transaction record by chain ID and transaction hash, failing closed
    /// when no database is attached.
    ///
    /// # Errors
    ///
    /// Returns an error if no database is configured or the database operation fails.
    pub async fn get_execution_transaction(
        &self,
        chain_id: u32,
        transaction_hash: &str,
    ) -> anyhow::Result<Option<ExecutionTransactionRow>> {
        let database = self.database.as_ref().ok_or_else(|| {
            anyhow::anyhow!("No durable store configured; refusing to load execution transaction")
        })?;

        database
            .get_execution_transaction(chain_id, transaction_hash)
            .await
    }

    /// Initializes the chain by seeding it in the database and creating necessary partitions.
    ///
    /// This method sets up the blockchain chain in the database, creates block and token
    /// partitions for optimal performance, and loads existing tokens into the cache.
    pub async fn initialize_chain(&mut self) {
        // Seed target adapter chain in database
        if let Some(database) = &self.database {
            if let Err(e) = database.seed_chain(&self.chain).await {
                log::error!(
                    "Error seeding chain in database: {e}. Continuing without database cache functionality"
                );
                return;
            }
            log::debug!("Chain seeded in the database");

            if let Err(e) = database.ensure_pool_event_block_hash_schema().await {
                log::error!("Error adding pool event block hash storage: {e}");
                return;
            }

            match database.create_block_partition(&self.chain).await {
                Ok(message) => log::debug!("Executing block partition creation: {message}"),
                Err(e) => log::error!(
                    "Error creating block partition for chain {}: {e}. Continuing without partition creation...",
                    self.chain.chain_id
                ),
            }

            match database.create_token_partition(&self.chain).await {
                Ok(message) => log::debug!("Executing token partition creation: {message}"),
                Err(e) => log::error!(
                    "Error creating token partition for chain {}: {e}. Continuing without partition creation...",
                    self.chain.chain_id
                ),
            }
        }

        if let Err(e) = self.load_tokens().await {
            log::error!("Error loading tokens from the database: {e}");
        }
    }

    /// Connects to the database and loads initial data.
    ///
    /// # Errors
    ///
    /// Returns an error if database seeding, token loading, or block loading fails.
    pub async fn connect(&mut self, from_block: u64) -> anyhow::Result<()> {
        log::debug!("Connecting and loading from_block {from_block}");

        if let Err(e) = self.load_tokens().await {
            log::error!("Error loading tokens from the database: {e}");
        }

        // TODO disable block syncing for now as we don't have timestamps yet configured
        // if let Err(e) = self.load_blocks(from_block).await {
        //     log::error!("Error loading blocks from database: {e}");
        // }

        Ok(())
    }

    /// Loads tokens from the database into the in-memory cache.
    async fn load_tokens(&mut self) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            let (tokens, invalid_tokens) = tokio::try_join!(
                database.load_tokens(Arc::clone(&self.chain)),
                database.load_invalid_token_addresses(self.chain.chain_id)
            )?;

            log::debug!(
                "Loading {} valid tokens and {} invalid tokens from cache database",
                tokens.len(),
                invalid_tokens.len()
            );

            self.tokens
                .extend(tokens.into_iter().map(|token| (token.address, token)));
            self.invalid_tokens.extend(invalid_tokens);
        }
        Ok(())
    }

    /// Loads DEX exchange pools from the database into the in-memory cache.
    ///
    /// Returns the loaded pools.
    ///
    /// # Errors
    ///
    /// Returns an error if the DEX has not been registered or if database operations fail.
    pub async fn load_pools(&mut self, dex_id: &DexType) -> anyhow::Result<Vec<Pool>> {
        let mut loaded_pools = Vec::new();

        if let Some(database) = &self.database {
            let dex = self
                .get_dex(dex_id)
                .ok_or_else(|| anyhow::anyhow!("DEX {dex_id:?} has not been registered"))?;
            let pool_rows = database
                .load_pools(Arc::clone(&self.chain), &dex_id.to_string())
                .await?;
            log::debug!(
                "Loading {} pools for DEX {} from cache database",
                pool_rows.len(),
                dex_id,
            );

            for pool_row in pool_rows {
                if let Some(pool) = self.build_pool_from_row(&pool_row, &dex) {
                    loaded_pools.push(pool.clone());
                    self.pools.insert(pool.pool_identifier, Arc::new(pool));
                }
            }
        }
        Ok(loaded_pools)
    }

    /// Loads a single DEX pool from the database into the in-memory cache.
    ///
    /// Returns the loaded pool, or `None` when it is absent from the database. Unlike
    /// [`load_pools`](Self::load_pools), this loads only the requested pool, so per-pool tools do
    /// not pay the cost of loading the whole DEX pool set.
    ///
    /// # Errors
    ///
    /// Returns an error if the DEX has not been registered or if database operations fail.
    pub async fn load_pool(
        &mut self,
        dex_id: &DexType,
        pool_identifier: &PoolIdentifier,
    ) -> anyhow::Result<Option<Pool>> {
        let dex = self
            .get_dex(dex_id)
            .ok_or_else(|| anyhow::anyhow!("DEX {dex_id:?} has not been registered"))?;

        let pool_row = {
            let Some(database) = &self.database else {
                return Ok(None);
            };
            database
                .load_pool(
                    Arc::clone(&self.chain),
                    &dex_id.to_string(),
                    pool_identifier,
                )
                .await?
        };

        let Some(pool_row) = pool_row else {
            return Ok(None);
        };
        let Some(pool) = self.build_pool_from_row(&pool_row, &dex) else {
            return Ok(None);
        };
        self.pools
            .insert(pool.pool_identifier, Arc::new(pool.clone()));
        Ok(Some(pool))
    }

    /// Builds a [`Pool`] from a database row using cached tokens.
    ///
    /// Returns `None` (after logging the reason) when a referenced token is missing from the cache
    /// or the stored pool identifier cannot be parsed.
    fn build_pool_from_row(&self, pool_row: &PoolRow, dex: &SharedDex) -> Option<Pool> {
        let Some(token0) = self.tokens.get(&pool_row.token0_address) else {
            log::error!(
                "Failed to load pool {} for DEX {}: Token0 with address {} not found in cache. \
                     This may indicate the token was not properly loaded from the database or the pool references an unknown token",
                pool_row.address,
                dex.name,
                pool_row.token0_address
            );
            return None;
        };

        let Some(token1) = self.tokens.get(&pool_row.token1_address) else {
            log::error!(
                "Failed to load pool {} for DEX {}: Token1 with address {} not found in cache. \
                     This may indicate the token was not properly loaded from the database or the pool references an unknown token",
                pool_row.address,
                dex.name,
                pool_row.token1_address
            );
            return None;
        };

        let Some(pool_identifier) = pool_row.pool_identifier.parse().ok() else {
            log::error!(
                "Invalid pool identifier '{}' in database for pool {}, skipping",
                pool_row.pool_identifier,
                pool_row.address
            );
            return None;
        };

        let ts_init = pool_row.creation_block_timestamp.unwrap_or_default();

        let mut pool = Pool::new(
            Arc::clone(&self.chain),
            Arc::clone(dex),
            pool_row.address,
            pool_identifier,
            pool_row.creation_block,
            token0.clone(),
            token1.clone(),
            pool_row.fee,
            pool_row.tick_spacing,
            ts_init,
        );

        if let Some(ref hook_address_str) = pool_row.hook_address
            && let Ok(hooks) = hook_address_str.parse()
        {
            pool.set_hooks(hooks);
        }

        if let Some(initial_sqrt_price_x96_str) = &pool_row.initial_sqrt_price_x96
            && let Ok(initial_sqrt_price_x96) = initial_sqrt_price_x96_str.parse()
            && let Some(initial_tick) = pool_row.initial_tick
        {
            pool.initialize(initial_sqrt_price_x96, initial_tick);
        }

        Some(pool)
    }

    /// Loads block timestamps from the database starting `from_block` number
    /// into the in-memory cache.
    #[allow(dead_code)]
    async fn load_blocks(&mut self, from_block: u64) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            let block_timestamps = database
                .load_block_timestamps(Arc::clone(&self.chain), from_block)
                .await?;

            // Verify block number sequence consistency
            if !block_timestamps.is_empty() {
                let first = block_timestamps.first().unwrap().number;
                let last = block_timestamps.last().unwrap().number;
                let expected_len = (last - first + 1) as usize;
                if block_timestamps.len() != expected_len {
                    anyhow::bail!(
                        "Block timestamps are not consistent and sequential. Expected {expected_len} blocks but got {}",
                        block_timestamps.len()
                    );
                }
            }

            if block_timestamps.is_empty() {
                log::debug!("No blocks found in database");
                return Ok(());
            }

            log::debug!(
                "Loading {} blocks timestamps from the cache database with last block number {}",
                block_timestamps.len(),
                block_timestamps.last().unwrap().number,
            );

            for block in block_timestamps {
                self.block_timestamps.insert(block.number, block.timestamp);
            }
        }
        Ok(())
    }

    /// Adds a block to the cache and persists it to the database if available.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the block to the database fails, or if the
    /// block hash is not valid 32-byte hex.
    pub async fn add_block(&mut self, block: Block) -> anyhow::Result<()> {
        // Populate in-memory first so the timestamp resolves even if persistence fails
        self.cache_block_metadata(&block)?;
        if let Some(database) = &self.database {
            database.add_block(self.chain.chain_id, &block).await?;
        }
        Ok(())
    }

    /// Adds multiple blocks to the cache and persists them to the database in batch if available.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the blocks to the database fails, or if a
    /// block hash is not valid 32-byte hex.
    pub async fn add_blocks_batch(
        &mut self,
        blocks: Vec<Block>,
        use_copy_command: bool,
    ) -> anyhow::Result<()> {
        if blocks.is_empty() {
            return Ok(());
        }

        // Validate every hash before persisting so a bad hash leaves no partial state.
        let hashes = blocks
            .iter()
            .map(|block| Self::parse_block_hash(&block.hash))
            .collect::<anyhow::Result<Vec<_>>>()?;

        if let Some(database) = &self.database {
            if use_copy_command {
                database
                    .add_blocks_copy(self.chain.chain_id, &blocks)
                    .await?;
            } else {
                database
                    .add_blocks_batch(self.chain.chain_id, &blocks)
                    .await?;
            }
        }

        // Update in-memory cache
        for (block, hash) in blocks.into_iter().zip(hashes) {
            self.block_timestamps.insert(block.number, block.timestamp);
            self.block_hashes.insert(block.number, hash);
        }

        Ok(())
    }

    /// Adds block timestamps observed while streaming pool events.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the block timestamps to the database fails,
    /// or if a block hash is not valid 32-byte hex.
    pub async fn add_pool_event_blocks_batch(&mut self, blocks: Vec<Block>) -> anyhow::Result<()> {
        if blocks.is_empty() {
            return Ok(());
        }

        // Validate every hash before persisting so a bad hash leaves no partial state.
        let hashes = blocks
            .iter()
            .map(|block| Self::parse_block_hash(&block.hash))
            .collect::<anyhow::Result<Vec<_>>>()?;

        if let Some(database) = &self.database {
            database
                .add_pool_event_blocks_batch(self.chain.chain_id, &blocks)
                .await?;
        }

        for (block, hash) in blocks.into_iter().zip(hashes) {
            self.block_timestamps.insert(block.number, block.timestamp);
            self.block_hashes.insert(block.number, hash);
        }

        Ok(())
    }

    /// Adds a DEX to the cache with the specified identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the DEX to the database fails.
    pub async fn add_dex(&mut self, dex: SharedDex) -> anyhow::Result<()> {
        log::debug!("Adding dex {} to the cache", dex.name);

        if let Some(database) = &self.database {
            database.add_dex(Arc::clone(&dex)).await?;
        }

        self.dexes.insert(dex.name, dex);
        Ok(())
    }

    /// Adds a liquidity pool/pair to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the pool to the database fails.
    pub async fn add_pool(&mut self, pool: Pool) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database.add_pool(&pool).await?;
        }

        self.pools.insert(pool.pool_identifier, Arc::new(pool));
        Ok(())
    }

    /// Adds multiple pools to the cache and persists them to the database in batch if available.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the pools to the database fails.
    pub async fn add_pools_batch(&mut self, pools: Vec<Pool>) -> anyhow::Result<()> {
        if pools.is_empty() {
            return Ok(());
        }

        if let Some(database) = &self.database {
            database.add_pools_copy(self.chain.chain_id, &pools).await?;
        }
        self.pools.extend(
            pools
                .into_iter()
                .map(|pool| (pool.pool_identifier, Arc::new(pool))),
        );

        Ok(())
    }

    /// Adds a [`Token`] to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the token to the database fails.
    pub async fn add_token(&mut self, token: Token) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database.add_token(&token).await?;
        }
        self.tokens.insert(token.address, token);
        Ok(())
    }

    /// Adds multiple tokens to the cache and persists them to the database in batch if available.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the tokens to the database fails.
    pub async fn add_tokens_batch(&mut self, tokens: Vec<Token>) -> anyhow::Result<()> {
        if tokens.is_empty() {
            return Ok(());
        }

        if let Some(database) = &self.database {
            database
                .add_tokens_copy(self.chain.chain_id, &tokens)
                .await?;
        }

        self.tokens
            .extend(tokens.into_iter().map(|token| (token.address, token)));

        Ok(())
    }

    /// Updates the in-memory token cache without persisting to the database.
    pub fn insert_token_in_memory(&mut self, token: Token) {
        self.tokens.insert(token.address, token);
    }

    /// Marks a token address as invalid in the in-memory cache without persisting to the database.
    pub fn insert_invalid_token_in_memory(&mut self, address: Address) {
        self.invalid_tokens.insert(address);
    }

    /// Adds an invalid token address with associated error information to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the invalid token to the database fails.
    pub async fn add_invalid_token(
        &mut self,
        address: Address,
        error_string: &str,
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database
                .add_invalid_token(self.chain.chain_id, &address, error_string)
                .await?;
        }
        self.invalid_tokens.insert(address);
        Ok(())
    }

    /// Adds a [`PoolSwap`] to the cache database if available.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the swap to the database fails.
    pub async fn add_pool_swap(&self, swap: &PoolSwap) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database.add_swap(self.chain.chain_id, swap).await?;
        }

        Ok(())
    }

    /// Adds a [`PoolLiquidityUpdate`] to the cache database if available.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the liquidity update to the database fails.
    pub async fn add_liquidity_update(
        &self,
        liquidity_update: &PoolLiquidityUpdate,
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database
                .add_pool_liquidity_update(self.chain.chain_id, liquidity_update)
                .await?;
        }

        Ok(())
    }

    /// Adds multiple [`PoolSwap`]s to the cache database in a single batch operation if available.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the swaps to the database fails.
    pub async fn add_pool_swaps_batch(
        &self,
        swaps: &[PoolSwap],
        use_copy_command: bool,
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            if use_copy_command {
                database
                    .add_pool_swaps_copy(self.chain.chain_id, swaps)
                    .await?;
            } else {
                database
                    .add_pool_swaps_batch(self.chain.chain_id, swaps)
                    .await?;
            }
        }

        Ok(())
    }

    /// Adds multiple [`PoolLiquidityUpdate`]s to the cache database in a single batch operation if available.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the liquidity updates to the database fails.
    pub async fn add_pool_liquidity_updates_batch(
        &self,
        updates: &[PoolLiquidityUpdate],
        use_copy_command: bool,
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            if use_copy_command {
                database
                    .add_pool_liquidity_updates_copy(self.chain.chain_id, updates)
                    .await?;
            } else {
                database
                    .add_pool_liquidity_updates_batch(self.chain.chain_id, updates)
                    .await?;
            }
        }

        Ok(())
    }

    /// Adds a batch of pool fee collect events to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the fee collects to the database fails.
    pub async fn add_pool_fee_collects_batch(
        &self,
        collects: &[PoolFeeCollect],
        use_copy_command: bool,
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            if use_copy_command {
                database
                    .copy_pool_fee_collects_batch(self.chain.chain_id, collects)
                    .await?;
            } else {
                database
                    .add_pool_collects_batch(self.chain.chain_id, collects)
                    .await?;
            }
        }

        Ok(())
    }

    /// Adds a batch of pool flash events to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the flash events to the database fails.
    pub async fn add_pool_flash_batch(&self, flash_events: &[PoolFlash]) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database
                .add_pool_flash_batch(self.chain.chain_id, flash_events)
                .await?;
        }

        Ok(())
    }

    /// Adds a batch of pool fee-protocol update events to the cache database.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the fee-protocol update events to the database fails.
    pub async fn add_pool_fee_protocol_updates_batch(
        &self,
        updates: &[PoolFeeProtocolUpdate],
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database
                .add_pool_fee_protocol_updates_batch(self.chain.chain_id, updates)
                .await?;
        }

        Ok(())
    }

    /// Adds a batch of pool protocol-fee withdrawal events to the cache database.
    ///
    /// # Errors
    ///
    /// Returns an error if adding the protocol-fee withdrawal events to the database fails.
    pub async fn add_pool_fee_protocol_collect_batch(
        &self,
        collects: &[PoolFeeProtocolCollect],
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database
                .add_pool_fee_protocol_collect_batch(self.chain.chain_id, collects)
                .await?;
        }

        Ok(())
    }

    /// Adds a pool snapshot to the cache database.
    ///
    /// This method saves the complete snapshot including:
    /// - Pool state and analytics (`pool_snapshot` table)
    /// - All positions at this snapshot (`pool_position` table)
    /// - All ticks at this snapshot (`pool_tick` table)
    ///
    /// # Errors
    ///
    /// Returns an error if adding the snapshot to the database fails.
    pub async fn add_pool_snapshot(
        &self,
        dex: &DexType,
        pool_identifier: &PoolIdentifier,
        snapshot: &PoolSnapshot,
    ) -> anyhow::Result<()> {
        // Reject stub snapshots at the pool's creation block: empty positions, empty ticks,
        // and the snapshot block matching pool creation indicates a bootstrap that bailed
        // before any liquidity events landed. A legitimately empty pool (e.g., fully burned)
        // would have its last_processed_event at the burn block, not at creation, so the
        // creation-block check preserves those valid checkpoints.
        if snapshot.positions.is_empty()
            && snapshot.ticks.is_empty()
            && let Some(pool) = self.pools.get(pool_identifier)
            && snapshot.block_position.number == pool.creation_block
        {
            log::warn!(
                "Refusing to persist empty stub snapshot for {} at pool creation block {}",
                snapshot.instrument_id,
                snapshot.block_position.number,
            );
            return Ok(());
        }

        if let Some(database) = &self.database {
            database
                .add_pool_snapshot_atomic(self.chain.chain_id, dex, pool_identifier, snapshot)
                .await?;
        }

        Ok(())
    }

    /// Updates the initial price and tick for a pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the database update fails.
    pub async fn update_pool_initialize_price_tick(
        &mut self,
        initialize_event: &InitializeEvent,
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database
                .update_pool_initial_price_tick(self.chain.chain_id, initialize_event)
                .await?;
        }

        // Update the cached pool if it exists
        let pool_identifier = initialize_event.pool_identifier;
        if let Some(cached_pool) = self.pools.get(&pool_identifier) {
            let mut updated_pool = (**cached_pool).clone();
            updated_pool.initialize(initialize_event.sqrt_price_x96, initialize_event.tick);

            self.pools.insert(pool_identifier, Arc::new(updated_pool));
        }

        Ok(())
    }

    /// Returns a reference to the `DexExtended` associated with the given name.
    #[must_use]
    pub fn get_dex(&self, dex_id: &DexType) -> Option<SharedDex> {
        self.dexes.get(dex_id).cloned()
    }

    /// Returns a list of registered `DexType` in the cache.
    #[must_use]
    pub fn get_registered_dexes(&self) -> HashSet<DexType> {
        self.dexes.keys().copied().collect()
    }

    /// Returns a reference to the pool associated with the given address.
    #[must_use]
    pub fn get_pool(&self, pool_identifier: &PoolIdentifier) -> Option<&SharedPool> {
        self.pools.get(pool_identifier)
    }

    /// Returns a reference to the `Token` associated with the given address.
    #[must_use]
    pub fn get_token(&self, address: &Address) -> Option<&Token> {
        self.tokens.get(address)
    }

    /// Checks if a token address is marked as invalid in the cache.
    ///
    /// Returns `true` if the address was previously recorded as invalid due to
    /// validation or processing failures.
    #[must_use]
    pub fn is_invalid_token(&self, address: &Address) -> bool {
        self.invalid_tokens.contains(address)
    }

    /// Saves the checkpoint block number indicating the last completed pool synchronization for a specific DEX.
    ///
    /// # Errors
    ///
    /// Returns an error if the database operation fails.
    pub async fn update_dex_last_synced_block(
        &self,
        dex: &DexType,
        block_number: u64,
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database
                .update_dex_last_synced_block(self.chain.chain_id, dex, block_number)
                .await
        } else {
            Ok(())
        }
    }

    /// Updates the last synced block number for a pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the database update fails.
    pub async fn update_pool_last_synced_block(
        &self,
        dex: &DexType,
        pool_identifier: &PoolIdentifier,
        block_number: u64,
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database
                .update_pool_last_synced_block(
                    self.chain.chain_id,
                    dex,
                    pool_identifier,
                    block_number,
                )
                .await
        } else {
            Ok(())
        }
    }

    /// Retrieves the saved checkpoint block number from the last completed pool synchronization for a specific DEX.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails.
    pub async fn get_dex_last_synced_block(&self, dex: &DexType) -> anyhow::Result<Option<u64>> {
        if let Some(database) = &self.database {
            database
                .get_dex_last_synced_block(self.chain.chain_id, dex)
                .await
        } else {
            Ok(None)
        }
    }

    /// Retrieves the last synced block number for a pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails.
    pub async fn get_pool_last_synced_block(
        &self,
        dex: &DexType,
        pool_identifier: &PoolIdentifier,
    ) -> anyhow::Result<Option<u64>> {
        if let Some(database) = &self.database {
            database
                .get_pool_last_synced_block(self.chain.chain_id, dex, pool_identifier)
                .await
        } else {
            Ok(None)
        }
    }

    pub(crate) async fn get_pool_event_sync_state(
        &self,
        dex: &DexType,
        pool_identifier: &PoolIdentifier,
    ) -> anyhow::Result<PoolEventSyncState> {
        if let Some(database) = &self.database {
            database
                .get_pool_event_sync_state(self.chain.chain_id, dex, pool_identifier)
                .await
        } else {
            Ok(PoolEventSyncState::default())
        }
    }

    pub(crate) async fn update_pool_event_sync(
        &self,
        dex: &DexType,
        pool_identifier: &PoolIdentifier,
        event_families: &[&str],
        block_number: u64,
        version: Option<u32>,
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            database
                .update_pool_event_sync(
                    self.chain.chain_id,
                    dex,
                    pool_identifier,
                    event_families,
                    block_number,
                    version,
                )
                .await
        } else {
            Ok(())
        }
    }

    /// Retrieves the maximum block number across all pool event tables for a given pool.
    ///
    /// # Errors
    ///
    /// Returns an error if any of the database queries fail.
    pub async fn get_pool_event_tables_last_block(
        &self,
        pool_identifier: &PoolIdentifier,
    ) -> anyhow::Result<Option<u64>> {
        if let Some(database) = &self.database {
            let (swaps_last_block, liquidity_last_block, collect_last_block, flash_last_block) = tokio::try_join!(
                database.get_table_last_block(
                    self.chain.chain_id,
                    "pool_swap_event",
                    pool_identifier
                ),
                database.get_table_last_block(
                    self.chain.chain_id,
                    "pool_liquidity_event",
                    pool_identifier
                ),
                database.get_table_last_block(
                    self.chain.chain_id,
                    "pool_collect_event",
                    pool_identifier
                ),
                database.get_table_last_block(
                    self.chain.chain_id,
                    "pool_flash_event",
                    pool_identifier
                ),
            )?;

            let max_block = [
                swaps_last_block,
                liquidity_last_block,
                collect_last_block,
                flash_last_block,
            ]
            .into_iter()
            .flatten()
            .max();
            Ok(max_block)
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        str::FromStr,
        sync::Arc,
        time::{SystemTime, UNIX_EPOCH},
    };

    use alloy::primitives::{B256, I256, U160, U256, address};
    use anyhow::Context;
    use futures_util::TryStreamExt;
    use nautilus_core::UnixNanos;
    use nautilus_infrastructure::sql::pg::{PostgresConnectOptions, get_postgres_connect_options};
    use nautilus_model::defi::{
        AmmType, Block, Blockchain, Chain, Dex, PoolProfiler, SharedChain, SharedDex, Token,
        data::{DexPoolData, block::BlockPosition},
        pool_analysis::{
            position::PoolPosition,
            snapshot::{PoolAnalytics, PoolSnapshot, PoolState},
        },
        tick_map::tick::PoolTick,
    };
    use rstest::rstest;
    use sqlx::{
        AssertSqlSafe, Error as SqlxError, PgPool,
        postgres::{PgConnectOptions, PgPoolOptions},
    };
    use tokio_util::sync::CancellationToken;
    use ustr::Ustr;

    use super::*;
    use crate::{
        cache::database::tests::{connect_test_database_with_pool_options, test_pool_options},
        config::BlockchainDataClientConfig,
        data::core::{BlockchainDataClientCore, SnapshotValidation},
    };

    fn test_cache() -> BlockchainCache {
        BlockchainCache::new(Arc::new(Chain::new(Blockchain::Ethereum, 1)))
    }

    #[rstest]
    fn cache_block_timestamp_records_in_memory() {
        let mut cache = test_cache();
        assert_eq!(cache.get_block_timestamp(100), None);

        cache.cache_block_timestamp(100, UnixNanos::from(1_700_000_000_000_000_000));

        assert_eq!(
            cache.get_block_timestamp(100),
            Some(&UnixNanos::from(1_700_000_000_000_000_000))
        );
    }

    #[tokio::test]
    async fn add_block_populates_metadata_without_database() {
        let mut cache = test_cache();
        let block = Block::new(
            "0x1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            "0x0".to_string(),
            42,
            Ustr::from("miner"),
            30_000_000,
            21_000,
            UnixNanos::from(1_700_000_000_000_000_000),
            Some(Blockchain::Ethereum),
        );

        cache.add_block(block).await.unwrap();

        assert_eq!(
            cache.get_block_timestamp(42),
            Some(&UnixNanos::from(1_700_000_000_000_000_000))
        );
        let expected =
            B256::from_str("0x1111111111111111111111111111111111111111111111111111111111111111")
                .unwrap();
        assert_eq!(cache.get_block_hash(42), Some(expected));
    }

    #[tokio::test]
    async fn add_blocks_batch_rejects_invalid_hash_without_partial_cache() {
        let mut cache = test_cache();
        let ts = UnixNanos::from(1_700_000_000_000_000_000);
        let mut bad = test_block(13, ts);
        bad.hash = "0xnotahash".to_string();

        let result = cache
            .add_blocks_batch(vec![test_block(12, ts), bad, test_block(14, ts)], false)
            .await;

        assert!(result.is_err());
        assert_eq!(cache.get_block_timestamp(12), None);
        assert_eq!(cache.get_block_timestamp(13), None);
        assert_eq!(cache.get_block_timestamp(14), None);
        assert_eq!(cache.get_block_hash(12), None);
    }

    #[tokio::test]
    async fn add_pool_event_blocks_batch_rejects_invalid_hash_without_partial_cache() {
        let mut cache = test_cache();
        let ts = UnixNanos::from(1_700_000_000_000_000_000);
        let mut bad = test_block(13, ts);
        bad.hash = "0xnotahash".to_string();

        let result = cache
            .add_pool_event_blocks_batch(vec![test_block(12, ts), bad, test_block(14, ts)])
            .await;

        assert!(result.is_err());
        assert_eq!(cache.get_block_timestamp(12), None);
        assert_eq!(cache.get_block_timestamp(13), None);
        assert_eq!(cache.get_block_timestamp(14), None);
        assert_eq!(cache.get_block_hash(12), None);
    }

    #[tokio::test]
    async fn pool_event_block_hash_schema_upgrades_legacy_table() -> anyhow::Result<()> {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        execute_schema_statement(
            &schema.admin_pool,
            format!(
                "ALTER TABLE {}.pool_event_block DROP COLUMN hash",
                schema.name
            ),
        )
        .await?;

        database.ensure_pool_event_block_hash_schema().await?;
        database
            .add_pool_event_blocks_batch(
                1,
                &[test_block(42, UnixNanos::from(1_700_000_000_000_000_000))],
            )
            .await?;

        let hash: String = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT hash FROM {}.pool_event_block WHERE chain_id = 1 AND number = 42",
            schema.name
        )))
        .fetch_one(&schema.admin_pool)
        .await?;
        let expected_hash = format!("0x{:064x}", 42);
        anyhow::ensure!(
            hash == expected_hash,
            "Unexpected persisted pool event block hash: {hash}"
        );

        schema.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn stream_pool_events_uses_pool_event_block_metadata_without_full_block()
    -> anyhow::Result<()> {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        let chain = arbitrum();
        let dex = uniswap_v3(&chain);
        let pool_address = address!("0xd13040d4fe917EE704158CfCB3338dCd2838B245");
        let pool_identifier = PoolIdentifier::from_address(pool_address);
        let instrument_id = Pool::create_instrument_id(chain.name, &dex, pool_identifier.as_str());
        let expected_ts = UnixNanos::from(1_700_000_000_123_456_789);

        database
            .add_pool_event_blocks_batch(chain.chain_id, &[test_block(12, expected_ts)])
            .await?;
        insert_pool_swap_event(
            &schema.admin_pool,
            &schema.name,
            chain.chain_id,
            &pool_identifier,
            12,
        )
        .await?;
        let events_result = database
            .stream_pool_events(chain, dex, instrument_id, pool_identifier, None, Some(12))
            .try_collect::<Vec<_>>()
            .await;

        drop(database);
        schema.cleanup().await?;

        let events = events_result?;
        let observed_metadata = match events.as_slice() {
            [DexPoolData::Swap(swap)] => {
                Some((swap.ts_event, swap.ts_init, swap.block_hash.clone()))
            }
            _ => None,
        };

        let expected_metadata = Some((expected_ts, expected_ts, Some(format!("0x{:064x}", 12))));
        if observed_metadata != expected_metadata {
            anyhow::bail!(
                "unexpected stream metadata: expected {expected_metadata:?}, observed {observed_metadata:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn stream_pool_events_round_trips_fee_protocol_update_in_order() -> anyhow::Result<()> {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        let chain = arbitrum();
        let dex = uniswap_v3(&chain);
        let pool_address = address!("0xd13040d4fe917EE704158CfCB3338dCd2838B245");
        let pool_identifier = PoolIdentifier::from_address(pool_address);
        let instrument_id = Pool::create_instrument_id(chain.name, &dex, pool_identifier.as_str());
        let ts = UnixNanos::from(1_700_000_000_000_000_000);

        database
            .add_pool_event_blocks_batch(chain.chain_id, &[test_block(12, ts), test_block(13, ts)])
            .await?;
        // Swap at block 12, SetFeeProtocol at block 13: stream must order swap before update.
        insert_pool_swap_event(
            &schema.admin_pool,
            &schema.name,
            chain.chain_id,
            &pool_identifier,
            12,
        )
        .await?;
        // Asymmetric values (4, 6) catch a token0/token1 column swap.
        let update = PoolFeeProtocolUpdate::new(
            Arc::clone(&chain),
            Arc::clone(&dex),
            instrument_id,
            pool_identifier,
            13,
            "0x00000000000000000000000000000000000000000000000000000000000000ab".to_string(),
            0,
            0,
            4,
            6,
            ts,
            ts,
        );
        database
            .add_pool_fee_protocol_updates_batch(chain.chain_id, std::slice::from_ref(&update))
            .await?;

        let events_result = database
            .stream_pool_events(chain, dex, instrument_id, pool_identifier, None, Some(13))
            .try_collect::<Vec<_>>()
            .await;

        drop(database);
        schema.cleanup().await?;

        let events = events_result?;
        match events.as_slice() {
            [DexPoolData::Swap(swap), DexPoolData::FeeProtocolUpdate(fp)] => {
                // Swap (block 12) must order before SetFeeProtocol (block 13); the asymmetric
                // (4, 6) values catch a token0/token1 column swap, and ts confirms the timestamp.
                let observed = (
                    swap.block,
                    fp.block,
                    fp.fee_protocol0_new,
                    fp.fee_protocol1_new,
                    fp.ts_event,
                );

                if observed != (12, 13, 4, 6, ts) {
                    anyhow::bail!("unexpected fee protocol round-trip: {observed:?}");
                }
            }
            other => anyhow::bail!("unexpected stream events: {other:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn stream_pool_events_round_trips_fee_protocol_update_integer_width() -> anyhow::Result<()>
    {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        let chain = arbitrum();
        let dex = pancakeswap_v3(&chain);
        let pool_address = address!("0xd13040d4fe917EE704158CfCB3338dCd2838B245");
        let pool_identifier = PoolIdentifier::from_address(pool_address);
        let instrument_id = Pool::create_instrument_id(chain.name, &dex, pool_identifier.as_str());
        let ts = UnixNanos::from(1_700_000_000_000_000_000);

        database
            .add_pool_event_blocks_batch(chain.chain_id, &[test_block(13, ts)])
            .await?;
        let update = PoolFeeProtocolUpdate::new(
            Arc::clone(&chain),
            Arc::clone(&dex),
            instrument_id,
            pool_identifier,
            13,
            "0x00000000000000000000000000000000000000000000000000000000000000ac".to_string(),
            0,
            0,
            40_000,
            65_535,
            ts,
            ts,
        );
        database
            .add_pool_fee_protocol_updates_batch(chain.chain_id, std::slice::from_ref(&update))
            .await?;

        let events_result = database
            .stream_pool_events(chain, dex, instrument_id, pool_identifier, None, Some(13))
            .try_collect::<Vec<_>>()
            .await;

        drop(database);
        schema.cleanup().await?;

        let events = events_result?;
        match events.as_slice() {
            [DexPoolData::FeeProtocolUpdate(fp)] => {
                let observed = (fp.fee_protocol0_new, fp.fee_protocol1_new, fp.ts_event);

                if observed != (40_000, 65_535, ts) {
                    anyhow::bail!("unexpected integer-width fee protocol round-trip: {observed:?}");
                }
            }
            other => anyhow::bail!("unexpected stream events: {other:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn stream_pool_events_round_trips_fee_protocol_collect_in_order() -> anyhow::Result<()> {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        let chain = arbitrum();
        let dex = uniswap_v3(&chain);
        let pool_address = address!("0xd13040d4fe917EE704158CfCB3338dCd2838B245");
        let pool_identifier = PoolIdentifier::from_address(pool_address);
        let instrument_id = Pool::create_instrument_id(chain.name, &dex, pool_identifier.as_str());
        let ts = UnixNanos::from(1_700_000_000_000_000_000);

        database
            .add_pool_event_blocks_batch(chain.chain_id, &[test_block(12, ts), test_block(13, ts)])
            .await?;
        // Swap at block 12, CollectProtocol at block 13: stream must order swap before withdrawal.
        insert_pool_swap_event(
            &schema.admin_pool,
            &schema.name,
            chain.chain_id,
            &pool_identifier,
            12,
        )
        .await?;
        // Asymmetric amounts (111, 222) catch a token0/token1 column swap.
        let collect = PoolFeeProtocolCollect::new(
            Arc::clone(&chain),
            Arc::clone(&dex),
            instrument_id,
            pool_identifier,
            13,
            "0x00000000000000000000000000000000000000000000000000000000000000cd".to_string(),
            0,
            0,
            address!("0xc36442b4a4522e871399cd717abdd847ab11fe88"),
            address!("0xa61da382c18d9d5beb905ea192bae25e4c15d512"),
            111,
            222,
            ts,
            ts,
        );
        database
            .add_pool_fee_protocol_collect_batch(chain.chain_id, std::slice::from_ref(&collect))
            .await?;

        let events_result = database
            .stream_pool_events(chain, dex, instrument_id, pool_identifier, None, Some(13))
            .try_collect::<Vec<_>>()
            .await;

        drop(database);
        schema.cleanup().await?;

        let events = events_result?;
        match events.as_slice() {
            [DexPoolData::Swap(swap), DexPoolData::FeeProtocolCollect(cp)] => {
                // Swap (block 12) must order before CollectProtocol (block 13); the asymmetric
                // (111, 222) amounts catch a token0/token1 column swap, and ts confirms the timestamp.
                let observed = (swap.block, cp.block, cp.amount0, cp.amount1, cp.ts_event);
                if observed != (12, 13, 111, 222, ts) {
                    anyhow::bail!("unexpected fee protocol collect round-trip: {observed:?}");
                }

                if cp.sender != address!("0xc36442b4a4522e871399cd717abdd847ab11fe88")
                    || cp.recipient != address!("0xa61da382c18d9d5beb905ea192bae25e4c15d512")
                {
                    anyhow::bail!(
                        "unexpected fee protocol collect addresses: sender={}, recipient={}",
                        cp.sender,
                        cp.recipient
                    );
                }
            }
            other => anyhow::bail!("unexpected stream events: {other:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    #[expect(clippy::panic_in_result_fn)]
    async fn pre_upgrade_pool_event_cache_backfills_protocol_families_idempotently()
    -> anyhow::Result<()> {
        let Some(mut clean) = pool_event_sync_fixture().await? else {
            return Ok(());
        };
        let Some(mut migrated) = pool_event_sync_fixture().await? else {
            clean.cache.database = None;
            clean.schema.cleanup().await?;
            return Ok(());
        };
        let target_block = 13;
        let event_families = [
            "swap",
            "mint",
            "burn",
            "collect",
            "initialize",
            "flash",
            "fee_protocol_update",
            "fee_protocol_collect",
        ];
        let blocks = [
            test_block(11, UnixNanos::from(1_700_000_011_000_000_000)),
            test_block(12, UnixNanos::from(1_700_000_012_000_000_000)),
            test_block(13, UnixNanos::from(1_700_000_013_000_000_000)),
        ];

        for fixture in [&mut clean, &mut migrated] {
            fixture
                .database()
                .add_pool_event_blocks_batch(fixture.chain.chain_id, &blocks)
                .await?;
            insert_pool_swap_event(
                &fixture.schema.admin_pool,
                &fixture.schema.name,
                fixture.chain.chain_id,
                &fixture.pool.pool_identifier,
                11,
            )
            .await?;
        }

        let (mut update, mut collect) = protocol_fee_events(&clean);
        clean
            .database()
            .add_pool_fee_protocol_updates_batch(
                clean.chain.chain_id,
                std::slice::from_ref(&update),
            )
            .await?;
        clean
            .database()
            .add_pool_fee_protocol_collect_batch(
                clean.chain.chain_id,
                std::slice::from_ref(&collect),
            )
            .await?;
        clean
            .cache
            .update_pool_event_sync(
                &DexType::UniswapV3,
                &clean.pool.pool_identifier,
                &event_families,
                target_block,
                Some(1),
            )
            .await?;

        migrated
            .cache
            .update_pool_last_synced_block(
                &DexType::UniswapV3,
                &migrated.pool.pool_identifier,
                target_block,
            )
            .await?;
        let pre_upgrade_state = migrated
            .cache
            .get_pool_event_sync_state(&DexType::UniswapV3, &migrated.pool.pool_identifier)
            .await?;

        migrated
            .database()
            .add_pool_fee_protocol_updates_batch(
                migrated.chain.chain_id,
                std::slice::from_ref(&update),
            )
            .await?;
        migrated
            .cache
            .update_pool_event_sync(
                &DexType::UniswapV3,
                &migrated.pool.pool_identifier,
                &["fee_protocol_update"],
                12,
                None,
            )
            .await?;
        let interrupted_state = migrated
            .cache
            .get_pool_event_sync_state(&DexType::UniswapV3, &migrated.pool.pool_identifier)
            .await?;

        migrated
            .database()
            .add_pool_fee_protocol_updates_batch(
                migrated.chain.chain_id,
                std::slice::from_ref(&update),
            )
            .await?;
        migrated
            .database()
            .add_pool_fee_protocol_collect_batch(
                migrated.chain.chain_id,
                std::slice::from_ref(&collect),
            )
            .await?;
        migrated
            .cache
            .update_pool_event_sync(
                &DexType::UniswapV3,
                &migrated.pool.pool_identifier,
                &["fee_protocol_update", "fee_protocol_collect"],
                target_block,
                None,
            )
            .await?;
        migrated
            .cache
            .update_pool_event_sync(
                &DexType::UniswapV3,
                &migrated.pool.pool_identifier,
                &event_families,
                target_block,
                Some(1),
            )
            .await?;

        let final_state = migrated
            .cache
            .get_pool_event_sync_state(&DexType::UniswapV3, &migrated.pool.pool_identifier)
            .await?;
        let clean_events = clean.events(target_block).await?;
        let migrated_events = migrated.events(target_block).await?;
        let mut swap = expected_swap(&clean);
        swap.block_hash = Some(blocks[0].hash.clone());
        update.block_hash = Some(blocks[1].hash.clone());
        collect.block_hash = Some(blocks[2].hash.clone());
        let expected_events = vec![
            DexPoolData::Swap(swap),
            DexPoolData::FeeProtocolUpdate(update),
            DexPoolData::FeeProtocolCollect(collect),
        ];

        clean.cache.database = None;
        migrated.cache.database = None;
        clean.schema.cleanup().await?;
        migrated.schema.cleanup().await?;

        assert_eq!(
            pre_upgrade_state,
            PoolEventSyncState {
                version: 0,
                last_full_sync_block: Some(target_block),
                family_blocks: Vec::new(),
            }
        );
        assert_eq!(
            interrupted_state,
            PoolEventSyncState {
                version: 0,
                last_full_sync_block: Some(target_block),
                family_blocks: vec![("fee_protocol_update".to_string(), 12)],
            }
        );
        assert_eq!(
            final_state,
            PoolEventSyncState {
                version: 1,
                last_full_sync_block: Some(target_block),
                family_blocks: vec![
                    ("burn".to_string(), target_block),
                    ("collect".to_string(), target_block),
                    ("fee_protocol_collect".to_string(), target_block),
                    ("fee_protocol_update".to_string(), target_block),
                    ("flash".to_string(), target_block),
                    ("initialize".to_string(), target_block),
                    ("mint".to_string(), target_block),
                    ("swap".to_string(), target_block),
                ],
            }
        );
        assert_eq!(clean_events, expected_events);
        assert_eq!(migrated_events, clean_events);
        Ok(())
    }

    #[tokio::test]
    async fn load_block_timestamps_prefers_full_block_over_pool_event_block() -> anyhow::Result<()>
    {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        let chain = arbitrum();
        let fallback_ts = UnixNanos::from(1_700_000_000_000_000_000);
        let pool_event_ts = UnixNanos::from(1_700_000_002_000_000_000);
        let full_block_ts = UnixNanos::from(1_700_000_001_000_000_000);

        database
            .add_pool_event_blocks_batch(
                chain.chain_id,
                &[test_block(20, fallback_ts), test_block(21, pool_event_ts)],
            )
            .await?;
        database
            .add_block(chain.chain_id, &test_block(21, full_block_ts))
            .await?;

        let rows_result = database.load_block_timestamps(chain, 20).await;

        drop(database);
        schema.cleanup().await?;

        let rows = rows_result?;
        let observed = rows
            .into_iter()
            .map(|row| (row.number, row.timestamp))
            .collect::<Vec<_>>();

        let expected = vec![(20, fallback_ts), (21, full_block_ts)];
        if observed != expected {
            anyhow::bail!(
                "unexpected block timestamps: expected {expected:?}, observed {observed:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn load_block_timestamps_uses_pool_event_block_when_full_block_timestamp_is_null()
    -> anyhow::Result<()> {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        let chain = arbitrum();
        let fallback_ts = UnixNanos::from(1_700_000_004_000_000_000);

        database
            .add_pool_event_blocks_batch(chain.chain_id, &[test_block(22, fallback_ts)])
            .await?;
        insert_block_without_timestamp(&schema.admin_pool, &schema.name, chain.chain_id, 22)
            .await?;

        let rows_result = database.load_block_timestamps(chain, 22).await;

        drop(database);
        schema.cleanup().await?;

        let rows = rows_result?;
        let observed = rows
            .into_iter()
            .map(|row| (row.number, row.timestamp))
            .collect::<Vec<_>>();

        let expected = vec![(22, fallback_ts)];
        if observed != expected {
            anyhow::bail!(
                "unexpected block timestamps: expected {expected:?}, observed {observed:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn load_pools_sets_pool_timestamps_from_pool_event_block() -> anyhow::Result<()> {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        let chain = arbitrum();
        let dex = uniswap_v3(&chain);
        let token0 = weth(&chain);
        let token1 = usdc(&chain);
        let pool_address = address!("0xd13040d4fe917EE704158CfCB3338dCd2838B245");
        let pool_identifier = PoolIdentifier::from_address(pool_address);
        let creation_block = 30;
        let creation_ts = UnixNanos::from(1_700_000_003_000_000_000);

        let pool = Pool::new(
            Arc::clone(&chain),
            Arc::clone(&dex),
            pool_address,
            pool_identifier,
            creation_block,
            token0.clone(),
            token1.clone(),
            Some(500),
            Some(10),
            UnixNanos::default(),
        );

        let mut cache = BlockchainCache::new(Arc::clone(&chain));
        cache.database = Some(database);

        cache.add_dex(dex).await?;
        cache.add_token(token0).await?;
        cache.add_token(token1).await?;
        cache.add_pool(pool).await?;
        let Some(database) = cache.database.as_ref() else {
            anyhow::bail!("cache database must be set");
        };
        database
            .add_pool_event_blocks_batch(chain.chain_id, &[test_block(creation_block, creation_ts)])
            .await?;

        let pools_result = cache.load_pools(&DexType::UniswapV3).await;

        cache.database = None;
        schema.cleanup().await?;

        let pools = pools_result?;
        let observed_timestamps = pools
            .first()
            .map(|pool| (pool.ts_event, pool.ts_init, pools.len()));

        let expected_timestamps = Some((creation_ts, creation_ts, 1));
        if observed_timestamps != expected_timestamps {
            anyhow::bail!(
                "unexpected pool timestamps: expected {expected_timestamps:?}, observed {observed_timestamps:?}"
            );
        }
        Ok(())
    }

    #[rstest]
    #[case("pool_position")]
    #[case("pool_tick")]
    #[tokio::test]
    async fn add_pool_snapshot_is_atomic_when_child_insert_fails(
        #[case] failing_table: &str,
    ) -> anyhow::Result<()> {
        let Some(fixture) = pool_event_sync_fixture().await? else {
            return Ok(());
        };

        let PoolEventSyncFixture {
            mut cache,
            schema,
            chain,
            pool,
            ..
        } = fixture;
        let database = cache
            .database
            .as_ref()
            .expect("cache database must be set")
            .clone();
        let ts = UnixNanos::from(1_700_000_000_123_456_789);
        database
            .add_pool_event_blocks_batch(chain.chain_id, &[test_block(100, ts)])
            .await?;
        execute_schema_statement(
            &schema.admin_pool,
            format!(
                "ALTER TABLE {}.{failing_table} ADD CONSTRAINT reject_pool_snapshot_child CHECK (FALSE) NOT VALID",
                schema.name
            ),
        )
        .await?;
        let snapshot = snapshot_with_complete_topology(&pool, 100, ts);

        let failed_write = cache
            .add_pool_snapshot(&DexType::UniswapV3, &pool.pool_identifier, &snapshot)
            .await;
        let failed_counts = snapshot_row_counts(&schema).await;
        let failed_load = database
            .load_latest_pool_snapshot(chain.chain_id, &pool.pool_identifier, None, true)
            .await;

        execute_schema_statement(
            &schema.admin_pool,
            format!(
                "ALTER TABLE {}.{failing_table} DROP CONSTRAINT reject_pool_snapshot_child",
                schema.name
            ),
        )
        .await?;
        let successful_write = cache
            .add_pool_snapshot(&DexType::UniswapV3, &pool.pool_identifier, &snapshot)
            .await;
        let successful_load = database
            .load_latest_pool_snapshot(chain.chain_id, &pool.pool_identifier, None, true)
            .await;
        let validation = database
            .get_pool_snapshot_validation_state(chain.chain_id, &pool.pool_identifier, 100, 7, 9)
            .await;

        cache.database = None;
        schema.cleanup().await?;

        let error = failed_write.expect_err("child insertion should fail");
        anyhow::ensure!(
            format!("{error:#}").contains("reject_pool_snapshot_child"),
            "unexpected child insertion failure: {error:#}"
        );
        assert_eq!(failed_counts?, (0, 0, 0));
        assert!(failed_load?.is_none());
        successful_write?;
        let mut loaded = successful_load?.expect("successful snapshot should load");
        let mut expected = snapshot.clone();
        expected.block_position = expected
            .block_position
            .with_block_hash(Some(format!("0x{:064x}", 100)));
        sort_snapshot_topology(&mut loaded);
        sort_snapshot_topology(&mut expected);
        assert_eq!(loaded, expected);
        assert_eq!(validation?.as_deref(), Some("replay"));
        Ok(())
    }

    #[tokio::test]
    async fn add_pool_snapshot_failed_upsert_preserves_committed_snapshot() -> anyhow::Result<()> {
        let Some(fixture) = pool_event_sync_fixture().await? else {
            return Ok(());
        };

        let PoolEventSyncFixture {
            mut cache,
            schema,
            chain,
            pool,
            ..
        } = fixture;
        let database = cache
            .database
            .as_ref()
            .expect("cache database must be set")
            .clone();
        let ts = UnixNanos::from(1_700_000_000_123_456_789);
        database
            .add_pool_event_blocks_batch(chain.chain_id, &[test_block(100, ts)])
            .await?;
        let snapshot = snapshot_with_complete_topology(&pool, 100, ts);
        cache
            .add_pool_snapshot(&DexType::UniswapV3, &pool.pool_identifier, &snapshot)
            .await?;
        database
            .set_pool_snapshot_validation_state(
                chain.chain_id,
                &pool.pool_identifier,
                100,
                7,
                9,
                "on_chain",
            )
            .await?;
        let before = database
            .load_latest_pool_snapshot(chain.chain_id, &pool.pool_identifier, None, true)
            .await;

        let mut changed = snapshot.clone();
        changed.state.current_tick = 84;
        changed.state.liquidity = 654_321;
        changed.state.set_uniswap_v3_fee_protocol(0x53);
        changed.analytics.total_swaps = 19;
        changed.positions[0].liquidity = 5_000;
        changed.positions[0].tokens_owed_0 = 1_103;
        changed.ticks[0].liquidity_gross = 6_100;
        changed.ticks[0].fee_growth_outside_0 = U256::from(6_301_u64);
        execute_schema_statement(
            &schema.admin_pool,
            format!(
                "ALTER TABLE {}.pool_tick ADD CONSTRAINT reject_pool_snapshot_child CHECK (FALSE) NOT VALID",
                schema.name
            ),
        )
        .await?;
        let failed_write = cache
            .add_pool_snapshot(&DexType::UniswapV3, &pool.pool_identifier, &changed)
            .await;
        let after = database
            .load_latest_pool_snapshot(chain.chain_id, &pool.pool_identifier, None, true)
            .await;
        let validation = database
            .get_pool_snapshot_validation_state(chain.chain_id, &pool.pool_identifier, 100, 7, 9)
            .await;

        cache.database = None;
        schema.cleanup().await?;

        let error = failed_write.expect_err("tick insertion should fail");
        anyhow::ensure!(
            format!("{error:#}").contains("reject_pool_snapshot_child"),
            "unexpected tick insertion failure: {error:#}"
        );
        let mut before = before?.expect("initial snapshot should load");
        let mut after = after?.expect("committed snapshot should remain loadable");
        anyhow::ensure!(
            before.state != changed.state
                && before.positions != changed.positions
                && before.ticks != changed.ticks,
            "failed attempt must contain changed parent, position, and tick values"
        );
        sort_snapshot_topology(&mut before);
        sort_snapshot_topology(&mut after);
        anyhow::ensure!(
            after == before,
            "Committed snapshot changed after failed upsert: after={after:?}, before={before:?}"
        );
        let validation = validation?;
        anyhow::ensure!(
            validation.as_deref() == Some("on_chain"),
            "Unexpected validation state after failed upsert: {validation:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn database_pool_snapshot_methods_preserve_standalone_contracts() -> anyhow::Result<()> {
        let Some(fixture) = pool_event_sync_fixture().await? else {
            return Ok(());
        };

        let PoolEventSyncFixture {
            cache,
            schema,
            chain,
            pool,
            ..
        } = fixture;
        let database = cache
            .database
            .as_ref()
            .expect("cache database must be set")
            .clone();
        let ts = UnixNanos::from(1_700_000_000_123_456_789);
        database
            .add_pool_event_blocks_batch(chain.chain_id, &[test_block(100, ts)])
            .await?;
        let snapshot = snapshot_with_complete_topology(&pool, 100, ts);

        let parent_write = database
            .add_pool_snapshot(
                chain.chain_id,
                &DexType::UniswapV3,
                &pool.pool_identifier,
                &snapshot,
            )
            .await;
        let parent_counts = snapshot_row_counts(&schema).await;
        let positions: Vec<(PoolIdentifier, PoolPosition)> = snapshot
            .positions
            .iter()
            .map(|position| (pool.pool_identifier, position.clone()))
            .collect();
        let positions_write = database
            .add_pool_positions_batch(chain.chain_id, 100, 7, 9, &positions)
            .await;
        let ticks: Vec<(PoolIdentifier, &PoolTick)> = snapshot
            .ticks
            .iter()
            .map(|tick| (pool.pool_identifier, tick))
            .collect();
        let ticks_write = database
            .add_pool_ticks_batch(chain.chain_id, 100, 7, 9, &ticks)
            .await;
        let loaded = database
            .load_latest_pool_snapshot(chain.chain_id, &pool.pool_identifier, None, true)
            .await;

        drop(cache);
        schema.cleanup().await?;

        parent_write?;
        let parent_counts = parent_counts?;
        anyhow::ensure!(
            parent_counts == (1, 0, 0),
            "Unexpected row counts after parent-only write: {parent_counts:?}"
        );
        positions_write?;
        ticks_write?;
        let mut loaded = loaded?.expect("standalone writes should load");
        let mut expected = snapshot.clone();
        expected.block_position = expected
            .block_position
            .with_block_hash(Some(format!("0x{:064x}", 100)));
        sort_snapshot_topology(&mut loaded);
        sort_snapshot_topology(&mut expected);
        anyhow::ensure!(
            loaded == expected,
            "Unexpected standalone snapshot: loaded={loaded:?}, expected={expected:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn add_pool_snapshot_rejects_empty_creation_block_stub() -> anyhow::Result<()> {
        let Some(fixture) = pool_event_sync_fixture().await? else {
            return Ok(());
        };

        let PoolEventSyncFixture {
            mut cache,
            schema,
            chain,
            pool,
            ..
        } = fixture;
        let database = cache
            .database
            .as_ref()
            .expect("cache database must be set")
            .clone();
        let ts = UnixNanos::from(1_700_000_000_123_456_789);
        database
            .add_pool_event_blocks_batch(chain.chain_id, &[test_block(pool.creation_block, ts)])
            .await?;
        let mut snapshot = snapshot_with_complete_topology(&pool, pool.creation_block, ts);
        snapshot.positions.clear();
        snapshot.ticks.clear();

        let write = cache
            .add_pool_snapshot(&DexType::UniswapV3, &pool.pool_identifier, &snapshot)
            .await;
        let counts = snapshot_row_counts(&schema).await;
        let loaded = database
            .load_latest_pool_snapshot(chain.chain_id, &pool.pool_identifier, None, true)
            .await;

        cache.database = None;
        schema.cleanup().await?;

        write?;
        let counts = counts?;
        anyhow::ensure!(
            counts == (0, 0, 0),
            "Unexpected row counts after creation-block stub rejection: {counts:?}"
        );
        anyhow::ensure!(
            loaded?.is_none(),
            "Creation-block stub snapshot was loadable"
        );
        Ok(())
    }

    #[tokio::test]
    async fn load_latest_pool_snapshot_filters_by_validation_state() -> anyhow::Result<()> {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        let chain = arbitrum();
        let dex = uniswap_v3(&chain);
        let token0 = weth(&chain);
        let token1 = usdc(&chain);
        let pool_address = address!("0xd13040d4fe917EE704158CfCB3338dCd2838B245");
        let pool_identifier = PoolIdentifier::from_address(pool_address);

        let pool = Pool::new(
            Arc::clone(&chain),
            Arc::clone(&dex),
            pool_address,
            pool_identifier,
            10, // creation block, distinct from the snapshot blocks below
            token0.clone(),
            token1.clone(),
            Some(500),
            Some(10),
            UnixNanos::default(),
        );
        let instrument_id = pool.instrument_id;
        let mut cache = BlockchainCache::new(Arc::clone(&chain));
        cache.database = Some(database);
        cache.add_dex(dex).await?;
        cache.add_token(token0).await?;
        cache.add_token(token1).await?;
        cache.add_pool(pool).await?;

        let ts = UnixNanos::from(1_700_000_000_000_000_000);
        let database = cache.database.as_ref().expect("cache database must be set");
        database
            .add_pool_event_blocks_batch(
                chain.chain_id,
                &[
                    test_block(100, ts),
                    test_block(150, ts),
                    test_block(200, ts),
                ],
            )
            .await?;

        // replay@100, on_chain@150, invalid@200: one snapshot per block with a distinct verdict.
        for (block, state) in [
            (100_u64, "replay"),
            (150_u64, "on_chain"),
            (200_u64, "invalid"),
        ] {
            let snapshot = PoolSnapshot::new(
                instrument_id,
                PoolState::default(),
                Vec::new(),
                Vec::new(),
                PoolAnalytics::default(),
                BlockPosition::new(block, "0xabc".to_string(), 0, 0),
                ts,
                ts,
            );
            cache
                .add_pool_snapshot(&DexType::UniswapV3, &pool_identifier, &snapshot)
                .await?;

            if state != "replay" {
                database
                    .set_pool_snapshot_validation_state(
                        chain.chain_id,
                        &pool_identifier,
                        block,
                        0,
                        0,
                        state,
                    )
                    .await?;
            }
        }

        let latest_valid = database
            .load_latest_pool_snapshot(chain.chain_id, &pool_identifier, None, true)
            .await;
        let latest_any = database
            .load_latest_pool_snapshot(chain.chain_id, &pool_identifier, None, false)
            .await;
        let stored_invalid = database
            .get_pool_snapshot_validation_state(chain.chain_id, &pool_identifier, 200, 0, 0)
            .await;
        let stored_on_chain = database
            .get_pool_snapshot_validation_state(chain.chain_id, &pool_identifier, 150, 0, 0)
            .await;

        cache.database = None;
        schema.cleanup().await?;

        let latest_valid_metadata = latest_valid?.map(|snapshot| {
            (
                snapshot.block_position.number,
                snapshot.block_position.block_hash,
            )
        });
        let latest_any_block = latest_any?.map(|s| s.block_position.number);
        let stored_invalid = stored_invalid?;
        let stored_on_chain = stored_on_chain?;

        // require_valid excludes 'invalid', so the latest usable snapshot is on_chain@150; without
        // the filter the newest row (invalid@200) wins. The stored verdict stays readable by primary
        // key and untouched by the load filter.
        if latest_valid_metadata != Some((150, Some(format!("0x{:064x}", 150))))
            || latest_any_block != Some(200)
            || stored_invalid.as_deref() != Some("invalid")
            || stored_on_chain.as_deref() != Some("on_chain")
        {
            anyhow::bail!(
                "unexpected load filter result: latest_valid_metadata={latest_valid_metadata:?}, latest_any_block={latest_any_block:?}, stored_invalid={stored_invalid:?}, stored_on_chain={stored_on_chain:?}"
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn add_pool_snapshot_upserts_existing_snapshot() -> anyhow::Result<()> {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        let chain = arbitrum();
        let dex = pancakeswap_v3(&chain);
        let token0 = weth(&chain);
        let token1 = usdc(&chain);
        let pool_address = address!("0xd13040d4fe917EE704158CfCB3338dCd2838B245");
        let pool_identifier = PoolIdentifier::from_address(pool_address);

        let pool = Pool::new(
            Arc::clone(&chain),
            Arc::clone(&dex),
            pool_address,
            pool_identifier,
            10,
            token0.clone(),
            token1.clone(),
            Some(500),
            Some(10),
            UnixNanos::default(),
        );
        let instrument_id = pool.instrument_id;
        let mut cache = BlockchainCache::new(Arc::clone(&chain));
        cache.database = Some(database);
        cache.add_dex(dex).await?;
        cache.add_token(token0).await?;
        cache.add_token(token1).await?;
        cache.add_pool(pool).await?;

        let ts = UnixNanos::from(1_700_000_000_000_000_000);
        let database = cache.database.as_ref().expect("cache database must be set");
        database
            .add_pool_event_blocks_batch(chain.chain_id, &[test_block(100, ts)])
            .await?;

        let mut state = PoolState::default();
        state.set_protocol_fee_basis_points(3_200, 4_000);
        let owner = address!("0000000000000000000000000000000000000001");
        let mut snapshot = PoolSnapshot::new(
            instrument_id,
            state,
            vec![PoolPosition::new(owner, -10, 10, 100)],
            vec![PoolTick::new(
                -10,
                100,
                100,
                U256::ZERO,
                U256::ZERO,
                true,
                100,
            )],
            PoolAnalytics::default(),
            BlockPosition::new(100, "0xabc".to_string(), 0, 0),
            ts,
            ts,
        );
        cache
            .add_pool_snapshot(&DexType::PancakeSwapV3, &pool_identifier, &snapshot)
            .await?;
        database
            .set_pool_snapshot_validation_state(
                chain.chain_id,
                &pool_identifier,
                100,
                0,
                0,
                "on_chain",
            )
            .await?;

        snapshot.state.set_protocol_fee_basis_points(3_300, 4_100);
        snapshot.positions[0].liquidity = 200;
        snapshot.ticks[0].liquidity_gross = 200;
        snapshot.ticks[0].liquidity_net = 200;
        cache
            .add_pool_snapshot(&DexType::PancakeSwapV3, &pool_identifier, &snapshot)
            .await?;

        let loaded = database
            .load_latest_pool_snapshot(chain.chain_id, &pool_identifier, None, false)
            .await?;
        let validation = database
            .get_pool_snapshot_validation_state(chain.chain_id, &pool_identifier, 100, 0, 0)
            .await?;

        cache.database = None;
        schema.cleanup().await?;

        let Some(loaded) = loaded else {
            anyhow::bail!("expected snapshot to load");
        };
        let observed = (
            loaded.state.fee_protocol,
            loaded.state.fee_protocol0_basis_points,
            loaded.state.fee_protocol1_basis_points,
            loaded.positions[0].liquidity,
            loaded.ticks[0].liquidity_gross,
            loaded.ticks[0].liquidity_net,
            validation,
        );

        if observed
            != (
                0,
                Some(3_300),
                Some(4_100),
                200,
                200,
                200,
                Some("on_chain".to_string()),
            )
        {
            anyhow::bail!("unexpected upserted snapshot state: {observed:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn load_pool_loads_only_the_requested_pool() -> anyhow::Result<()> {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        let chain = arbitrum();
        let dex = uniswap_v3(&chain);
        let token0 = weth(&chain);
        let token1 = usdc(&chain);
        let pool_address = address!("0xd13040d4fe917EE704158CfCB3338dCd2838B245");
        let pool_identifier = PoolIdentifier::from_address(pool_address);
        let absent_identifier =
            PoolIdentifier::from_address(address!("0x1111111111111111111111111111111111111111"));

        let pool = Pool::new(
            Arc::clone(&chain),
            Arc::clone(&dex),
            pool_address,
            pool_identifier,
            30,
            token0.clone(),
            token1.clone(),
            Some(500),
            Some(10),
            UnixNanos::default(),
        );
        let mut cache = BlockchainCache::new(Arc::clone(&chain));
        cache.database = Some(database);
        cache.add_dex(dex).await?;
        cache.add_token(token0).await?;
        cache.add_token(token1).await?;
        cache.add_pool(pool).await?;

        // Drop the in-memory pool so load_pool must read it back from the database, then prove it
        // repopulates the cache for exactly the requested pool and reports None for an absent one.
        cache.pools.clear();
        let loaded = cache.load_pool(&DexType::UniswapV3, &pool_identifier).await;
        let cached_after_load = cache.get_pool(&pool_identifier).is_some();
        let absent = cache
            .load_pool(&DexType::UniswapV3, &absent_identifier)
            .await;

        cache.database = None;
        schema.cleanup().await?;

        let loaded_id = loaded?.map(|pool| pool.pool_identifier);
        let absent_is_some = absent?.is_some();

        if loaded_id != Some(pool_identifier) || !cached_after_load || absent_is_some {
            anyhow::bail!(
                "unexpected load_pool result: loaded_id={loaded_id:?}, cached_after_load={cached_after_load}, absent_is_some={absent_is_some}"
            );
        }

        Ok(())
    }

    // check_snapshot_validity lives on the data client but exercises the cache DB read path, so its
    // RPC-unreachable test reuses this module's isolated-schema scaffolding. It runs fully only when
    // both Postgres and an ENVIO_API_TOKEN are present (the live-smoke setup) and skips otherwise.
    #[tokio::test]
    async fn check_snapshot_validity_reports_stored_verdict_when_rpc_unreachable()
    -> anyhow::Result<()> {
        // BlockchainDataClientCore::new builds a HyperSyncClient, which requires a UUID token; the
        // crate denies unsafe_code, so the test cannot inject one. Skip when it is absent (checked
        // before opening a schema to avoid leaking it).
        if std::env::var("ENVIO_API_TOKEN").is_err() {
            return Ok(());
        }
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(());
        };
        let chain = arbitrum();
        let dex = uniswap_v3(&chain);
        let token0 = weth(&chain);
        let token1 = usdc(&chain);
        let pool_address = address!("0xd13040d4fe917EE704158CfCB3338dCd2838B245");
        let pool_identifier = PoolIdentifier::from_address(pool_address);
        let pool = Pool::new(
            Arc::clone(&chain),
            Arc::clone(&dex),
            pool_address,
            pool_identifier,
            10,
            token0.clone(),
            token1.clone(),
            Some(500),
            Some(10),
            UnixNanos::default(),
        );
        let instrument_id = pool.instrument_id;

        // Unreachable RPC so the on-chain compare cannot fetch the block and must fall back to the
        // stored verdict.
        let config = BlockchainDataClientConfig::builder()
            .chain(Arc::clone(&chain))
            .dex_ids(vec![DexType::UniswapV3])
            .http_rpc_url("http://127.0.0.1:9".into())
            .use_hypersync_for_live_data(true)
            .build();
        let mut core =
            BlockchainDataClientCore::new(config, None, None, CancellationToken::new()).unwrap();
        core.cache.database = Some(database);
        core.cache.add_dex(dex).await?;
        core.cache.add_token(token0).await?;
        core.cache.add_token(token1).await?;
        core.cache.add_pool(pool.clone()).await?;

        // Persist an `invalid` verdict at the watermark the profiler will report.
        let ts = UnixNanos::from(1_700_000_000_000_000_000);
        let block_position = BlockPosition::new(200, "0xabc".to_string(), 0, 0);
        let snapshot = PoolSnapshot::new(
            instrument_id,
            PoolState::default(),
            Vec::new(),
            Vec::new(),
            PoolAnalytics::default(),
            block_position.clone(),
            ts,
            ts,
        );
        core.cache
            .add_pool_snapshot(&DexType::UniswapV3, &pool_identifier, &snapshot)
            .await?;
        core.cache
            .database
            .as_ref()
            .expect("cache database must be set")
            .set_pool_snapshot_validation_state(
                chain.chain_id,
                &pool_identifier,
                200,
                0,
                0,
                "invalid",
            )
            .await?;
        core.cache
            .add_pool_snapshot(&DexType::UniswapV3, &pool_identifier, &snapshot)
            .await?;

        let mut profiler = PoolProfiler::new(Arc::new(pool));
        profiler
            .initialize(U160::from_str_radix("3cb0adde486484998be0b", 16).unwrap())
            .expect("profiler should initialize from a known sqrt price");
        profiler.last_processed_event = Some(block_position);
        profiler.last_processed_ts = Some(ts);

        let reported = core.check_snapshot_validity(&profiler, false).await;
        let stored_after = core
            .cache
            .database
            .as_ref()
            .expect("cache database must be set")
            .get_pool_snapshot_validation_state(chain.chain_id, &pool_identifier, 200, 0, 0)
            .await;

        core.cache.database = None;
        schema.cleanup().await?;

        // The RPC could not reach the block, so the reported verdict comes from the stored row, and
        // the stored row is left untouched (a transient RPC failure must not clobber a definitive
        // verdict).
        let reported = reported?;
        let stored_after = stored_after?;
        if reported != SnapshotValidation::Invalid || stored_after.as_deref() != Some("invalid") {
            anyhow::bail!(
                "unexpected validity result: reported={reported:?}, stored_after={stored_after:?}"
            );
        }

        Ok(())
    }

    struct PoolEventSyncFixture {
        cache: BlockchainCache,
        schema: TestSchema,
        chain: SharedChain,
        dex: SharedDex,
        pool: Pool,
    }

    impl PoolEventSyncFixture {
        fn database(&self) -> &BlockchainCacheDatabase {
            self.cache
                .database
                .as_ref()
                .expect("cache database must be set")
        }

        async fn events(&self, to_block: u64) -> anyhow::Result<Vec<DexPoolData>> {
            self.database()
                .stream_pool_events(
                    Arc::clone(&self.chain),
                    Arc::clone(&self.dex),
                    self.pool.instrument_id,
                    self.pool.pool_identifier,
                    None,
                    Some(to_block),
                )
                .try_collect()
                .await
        }
    }

    async fn pool_event_sync_fixture() -> anyhow::Result<Option<PoolEventSyncFixture>> {
        let Some((database, schema)) = connect_cache_test_database().await? else {
            return Ok(None);
        };
        let chain = arbitrum();
        let dex = uniswap_v3(&chain);
        let token0 = weth(&chain);
        let token1 = usdc(&chain);
        let pool_address = address!("0xd13040d4fe917EE704158CfCB3338dCd2838B245");
        let pool = Pool::new(
            Arc::clone(&chain),
            Arc::clone(&dex),
            pool_address,
            PoolIdentifier::from_address(pool_address),
            10,
            token0.clone(),
            token1.clone(),
            Some(500),
            Some(10),
            UnixNanos::default(),
        );
        let mut cache = BlockchainCache::new(Arc::clone(&chain));
        cache.database = Some(database);
        cache.add_dex(Arc::clone(&dex)).await?;
        cache.add_token(token0).await?;
        cache.add_token(token1).await?;
        cache.add_pool(pool.clone()).await?;

        Ok(Some(PoolEventSyncFixture {
            cache,
            schema,
            chain,
            dex,
            pool,
        }))
    }

    fn snapshot_with_complete_topology(
        pool: &Pool,
        block: u64,
        timestamp: UnixNanos,
    ) -> PoolSnapshot {
        let state = PoolState {
            current_tick: 42,
            price_sqrt_ratio_x96: U160::from(9_876_543_u64),
            liquidity: 123_456,
            protocol_fees_token0: U256::from(11_u64),
            protocol_fees_token1: U256::from(22_u64),
            fee_protocol: 0,
            fee_protocol0_basis_points: Some(3_200),
            fee_protocol1_basis_points: Some(4_100),
            fee_growth_global_0: U256::from(33_u64),
            fee_growth_global_1: U256::from(44_u64),
        };

        let analytics = PoolAnalytics {
            total_amount0_deposited: U256::from(55_u64),
            total_amount1_deposited: U256::from(66_u64),
            total_amount0_collected: U256::from(77_u64),
            total_amount1_collected: U256::from(88_u64),
            total_swaps: 9,
            total_mints: 8,
            total_burns: 7,
            total_fee_collects: 6,
            total_flashes: 5,
            liquidity_utilization_rate: 0.625,
        };

        let positions = vec![
            PoolPosition {
                owner: address!("0000000000000000000000000000000000000001"),
                tick_lower: -120,
                tick_upper: 60,
                liquidity: 1_000,
                fee_growth_inside_0_last: U256::from(101_u64),
                fee_growth_inside_1_last: U256::from(102_u64),
                tokens_owed_0: 103,
                tokens_owed_1: 104,
                total_amount0_deposited: U256::from(105_u64),
                total_amount1_deposited: U256::from(106_u64),
                total_amount0_collected: 107,
                total_amount1_collected: 108,
            },
            PoolPosition {
                owner: address!("0000000000000000000000000000000000000002"),
                tick_lower: -120,
                tick_upper: 60,
                liquidity: 2_000,
                fee_growth_inside_0_last: U256::from(201_u64),
                fee_growth_inside_1_last: U256::from(202_u64),
                tokens_owed_0: 203,
                tokens_owed_1: 204,
                total_amount0_deposited: U256::from(205_u64),
                total_amount1_deposited: U256::from(206_u64),
                total_amount0_collected: 207,
                total_amount1_collected: 208,
            },
        ];
        let ticks = vec![
            PoolTick::new(
                -120,
                1_100,
                1_000,
                U256::from(301_u64),
                U256::from(302_u64),
                true,
                90,
            ),
            PoolTick::new(
                60,
                3_100,
                -1_000,
                U256::from(401_u64),
                U256::from(402_u64),
                true,
                91,
            ),
            PoolTick::new(
                120,
                2_100,
                -2_000,
                U256::from(501_u64),
                U256::from(502_u64),
                true,
                92,
            ),
        ];
        let block_position = BlockPosition::new(block, format!("0x{block:064x}"), 7, 9);

        PoolSnapshot::new(
            pool.instrument_id,
            state,
            positions,
            ticks,
            analytics,
            block_position,
            timestamp,
            timestamp,
        )
    }

    fn sort_snapshot_topology(snapshot: &mut PoolSnapshot) {
        snapshot.positions.sort_by_key(|position| {
            (
                position.owner.to_string(),
                position.tick_lower,
                position.tick_upper,
            )
        });

        snapshot.ticks.sort_by_key(|tick| tick.value);
    }

    async fn snapshot_row_counts(schema: &TestSchema) -> anyhow::Result<(i64, i64, i64)> {
        let counts = sqlx::query_as::<_, (i64, i64, i64)>(AssertSqlSafe(format!(
            "SELECT \
                 (SELECT COUNT(*) FROM {0}.pool_snapshot), \
                 (SELECT COUNT(*) FROM {0}.pool_position), \
                 (SELECT COUNT(*) FROM {0}.pool_tick)",
            schema.name
        )))
        .fetch_one(&schema.admin_pool)
        .await?;
        Ok(counts)
    }

    fn protocol_fee_events(
        fixture: &PoolEventSyncFixture,
    ) -> (PoolFeeProtocolUpdate, PoolFeeProtocolCollect) {
        let update = PoolFeeProtocolUpdate::new(
            Arc::clone(&fixture.chain),
            Arc::clone(&fixture.dex),
            fixture.pool.instrument_id,
            fixture.pool.pool_identifier,
            12,
            "0x00000000000000000000000000000000000000000000000000000000000000ab".to_string(),
            1,
            1,
            4,
            6,
            UnixNanos::from(1_700_000_012_000_000_000),
            UnixNanos::from(1_700_000_012_000_000_000),
        );
        let collect = PoolFeeProtocolCollect::new(
            Arc::clone(&fixture.chain),
            Arc::clone(&fixture.dex),
            fixture.pool.instrument_id,
            fixture.pool.pool_identifier,
            13,
            "0x00000000000000000000000000000000000000000000000000000000000000cd".to_string(),
            2,
            2,
            address!("0xc36442b4a4522e871399cd717abdd847ab11fe88"),
            address!("0xa61da382c18d9d5beb905ea192bae25e4c15d512"),
            111,
            222,
            UnixNanos::from(1_700_000_013_000_000_000),
            UnixNanos::from(1_700_000_013_000_000_000),
        );
        (update, collect)
    }

    fn expected_swap(fixture: &PoolEventSyncFixture) -> PoolSwap {
        PoolSwap::new(
            Arc::clone(&fixture.chain),
            Arc::clone(&fixture.dex),
            fixture.pool.instrument_id,
            fixture.pool.pool_identifier,
            11,
            "0x000000000000000000000000000000000000000000000000000000000000000c".to_string(),
            0,
            0,
            UnixNanos::from(1_700_000_011_000_000_000),
            UnixNanos::from(1_700_000_011_000_000_000),
            address!("0x1111111111111111111111111111111111111111"),
            address!("0x2222222222222222222222222222222222222222"),
            I256::try_from(-1_000_000_000_000_000_000_i128).unwrap(),
            I256::try_from(2_000_000_i128).unwrap(),
            U160::from(79_228_162_514_264_337_593_543_950_336_u128),
            1_000_000,
            0,
        )
    }

    async fn connect_cache_test_database()
    -> anyhow::Result<Option<(BlockchainCacheDatabase, TestSchema)>> {
        connect_cache_test_database_with_options(&[], test_pool_options()).await
    }

    pub(crate) async fn connect_cache_test_database_with_options(
        options: &[(&str, &str)],
        pool_options: PgPoolOptions,
    ) -> anyhow::Result<Option<(BlockchainCacheDatabase, TestSchema)>> {
        let config = get_postgres_connect_options(None, None, None, None, None);
        let mut connect_options: PgConnectOptions = config.clone().into();
        let Some(mut admin_pool) =
            connect_cache_test_pool(connect_options.clone(), &config.username).await
        else {
            return Ok(None);
        };
        let schema_name = cache_test_schema_name();

        if let Err(e) = create_cache_test_schema(&admin_pool, &schema_name).await {
            if !is_database_create_permission_denied(&e) || config.username == "postgres" {
                return Err(e);
            }

            eprintln!(
                "Postgres role {} cannot create isolated blockchain cache test schema; retrying with postgres role: {e}",
                config.username
            );
            admin_pool.close().await;
            connect_options = postgres_test_connect_options(&config);
            admin_pool = test_pool_options()
                .max_connections(1)
                .min_connections(0)
                .connect_with(connect_options.clone())
                .await
                .with_context(|| {
                    format!("failed to connect as postgres after cache test schema creation failed: {e:#}")
                })?;

            create_cache_test_schema(&admin_pool, &schema_name).await?;
        }

        let database = connect_test_database_with_pool_options(
            connect_options
                .options([("search_path", format!("{schema_name},public"))])
                .options(options.iter().copied()),
            pool_options,
        )
        .await?;

        Ok(Some((
            database,
            TestSchema {
                admin_pool,
                name: schema_name,
            },
        )))
    }

    async fn connect_cache_test_pool(
        connect_options: PgConnectOptions,
        username: &str,
    ) -> Option<PgPool> {
        match PgPoolOptions::new()
            .max_connections(1)
            .connect_with(connect_options)
            .await
        {
            Ok(pool) => Some(pool),
            Err(e) => {
                eprintln!(
                    "Postgres connection as {username} failed; skipping blockchain cache DB test: {e}"
                );
                None
            }
        }
    }

    fn postgres_test_connect_options(config: &PostgresConnectOptions) -> PgConnectOptions {
        PostgresConnectOptions::new(
            config.host.clone(),
            config.port,
            String::from("postgres"),
            config.password.clone(),
            config.database.clone(),
        )
        .into()
    }

    fn is_database_create_permission_denied(error: &anyhow::Error) -> bool {
        match error.downcast_ref::<SqlxError>() {
            Some(SqlxError::Database(database_error)) => {
                database_error
                    .code()
                    .is_some_and(|code| code.as_ref() == "42501")
                    && database_error
                        .message()
                        .contains("permission denied for database")
            }
            _ => false,
        }
    }

    pub(crate) struct TestSchema {
        admin_pool: PgPool,
        name: String,
    }

    impl TestSchema {
        pub(crate) async fn cleanup(self) -> anyhow::Result<()> {
            drop_cache_test_schema(&self.admin_pool, &self.name).await?;
            self.admin_pool.close().await;
            Ok(())
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "test schema declares the narrow table set used by cache SQL"
    )]
    async fn create_cache_test_schema(pool: &PgPool, schema: &str) -> anyhow::Result<()> {
        execute_schema_statement(pool, format!("CREATE SCHEMA {schema}")).await?;

        let statements = [
            format!("CREATE DOMAIN {schema}.U256 AS NUMERIC(78, 0)"),
            format!("CREATE DOMAIN {schema}.U160 AS NUMERIC(49, 0)"),
            format!("CREATE DOMAIN {schema}.U128 AS NUMERIC(39, 0)"),
            format!("CREATE DOMAIN {schema}.I128 AS NUMERIC(39, 0)"),
            format!(
                r#"
                CREATE TABLE {schema}."chain" (
                    chain_id INTEGER PRIMARY KEY,
                    name TEXT NOT NULL
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."block" (
                    chain_id INTEGER NOT NULL,
                    number BIGINT NOT NULL,
                    hash TEXT,
                    parent_hash TEXT,
                    miner TEXT,
                    gas_limit BIGINT,
                    gas_used BIGINT,
                    timestamp TEXT,
                    base_fee_per_gas TEXT,
                    blob_gas_used TEXT,
                    excess_blob_gas TEXT,
                    l1_gas_price TEXT,
                    l1_gas_used BIGINT,
                    l1_fee_scalar BIGINT,
                    PRIMARY KEY (chain_id, number)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool_event_block" (
                    chain_id INTEGER NOT NULL,
                    number BIGINT NOT NULL,
                    hash TEXT,
                    timestamp TEXT NOT NULL,
                    PRIMARY KEY (chain_id, number)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."token" (
                    chain_id INTEGER NOT NULL,
                    address TEXT NOT NULL,
                    symbol TEXT,
                    name TEXT,
                    decimals INTEGER,
                    error TEXT,
                    PRIMARY KEY (chain_id, address)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."dex" (
                    chain_id INTEGER NOT NULL,
                    name TEXT NOT NULL,
                    factory_address TEXT NOT NULL,
                    creation_block BIGINT NOT NULL,
                    last_full_sync_pools_block_number BIGINT,
                    PRIMARY KEY (chain_id, name),
                    UNIQUE (chain_id, factory_address)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool" (
                    chain_id INTEGER NOT NULL,
                    dex_name TEXT NOT NULL,
                    address TEXT NOT NULL,
                    pool_identifier TEXT NOT NULL,
                    creation_block BIGINT NOT NULL,
                    token0_chain INTEGER NOT NULL,
                    token0_address TEXT NOT NULL,
                    token1_chain INTEGER NOT NULL,
                    token1_address TEXT NOT NULL,
                    fee INTEGER,
                    tick_spacing INTEGER,
                    initial_tick INTEGER,
                    initial_sqrt_price_x96 TEXT,
                    hook_address TEXT,
                    last_full_sync_block_number BIGINT,
                    event_sync_version INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (chain_id, dex_name, pool_identifier)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool_event_sync" (
                    chain_id INTEGER NOT NULL,
                    dex_name TEXT NOT NULL,
                    pool_identifier TEXT NOT NULL,
                    event_family TEXT NOT NULL,
                    last_full_sync_block_number BIGINT NOT NULL,
                    PRIMARY KEY (chain_id, dex_name, pool_identifier, event_family)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool_swap_event" (
                    chain_id INTEGER NOT NULL,
                    pool_identifier TEXT NOT NULL,
                    dex_name TEXT NOT NULL,
                    block BIGINT NOT NULL,
                    transaction_hash TEXT NOT NULL,
                    transaction_index INTEGER NOT NULL,
                    log_index INTEGER NOT NULL,
                    sender TEXT NOT NULL,
                    recipient TEXT NOT NULL,
                    sqrt_price_x96 TEXT NOT NULL,
                    liquidity TEXT NOT NULL,
                    tick INTEGER NOT NULL,
                    amount0 TEXT NOT NULL,
                    amount1 TEXT NOT NULL,
                    order_side TEXT,
                    base_quantity NUMERIC,
                    quote_quantity NUMERIC,
                    spot_price NUMERIC,
                    execution_price NUMERIC,
                    UNIQUE(chain_id, transaction_hash, log_index)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool_liquidity_event" (
                    chain_id INTEGER NOT NULL,
                    pool_identifier TEXT NOT NULL,
                    dex_name TEXT NOT NULL,
                    block BIGINT NOT NULL,
                    transaction_hash TEXT NOT NULL,
                    transaction_index INTEGER NOT NULL,
                    log_index INTEGER NOT NULL,
                    event_type TEXT NOT NULL,
                    sender TEXT,
                    owner TEXT NOT NULL,
                    position_liquidity TEXT NOT NULL,
                    amount0 TEXT NOT NULL,
                    amount1 TEXT NOT NULL,
                    tick_lower INTEGER NOT NULL,
                    tick_upper INTEGER NOT NULL,
                    UNIQUE(chain_id, transaction_hash, log_index)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool_collect_event" (
                    chain_id INTEGER NOT NULL,
                    pool_identifier TEXT NOT NULL,
                    dex_name TEXT NOT NULL,
                    block BIGINT NOT NULL,
                    transaction_hash TEXT NOT NULL,
                    transaction_index INTEGER NOT NULL,
                    log_index INTEGER NOT NULL,
                    owner TEXT NOT NULL,
                    amount0 TEXT NOT NULL,
                    amount1 TEXT NOT NULL,
                    tick_lower INTEGER NOT NULL,
                    tick_upper INTEGER NOT NULL,
                    UNIQUE(chain_id, transaction_hash, log_index)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool_flash_event" (
                    chain_id INTEGER NOT NULL,
                    pool_identifier TEXT NOT NULL,
                    dex_name TEXT NOT NULL,
                    block BIGINT NOT NULL,
                    transaction_hash TEXT NOT NULL,
                    transaction_index INTEGER NOT NULL,
                    log_index INTEGER NOT NULL,
                    sender TEXT NOT NULL,
                    recipient TEXT NOT NULL,
                    amount0 TEXT NOT NULL,
                    amount1 TEXT NOT NULL,
                    paid0 TEXT NOT NULL,
                    paid1 TEXT NOT NULL,
                    UNIQUE(chain_id, transaction_hash, log_index)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool_fee_protocol_update_event" (
                    chain_id INTEGER NOT NULL,
                    pool_identifier TEXT NOT NULL,
                    dex_name TEXT NOT NULL,
                    block BIGINT NOT NULL,
                    transaction_hash TEXT NOT NULL,
                    transaction_index INTEGER NOT NULL,
                    log_index INTEGER NOT NULL,
                    fee_protocol0_new INTEGER NOT NULL,
                    fee_protocol1_new INTEGER NOT NULL,
                    UNIQUE(chain_id, transaction_hash, log_index)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool_fee_protocol_collect_event" (
                    chain_id INTEGER NOT NULL,
                    pool_identifier TEXT NOT NULL,
                    dex_name TEXT NOT NULL,
                    block BIGINT NOT NULL,
                    transaction_hash TEXT NOT NULL,
                    transaction_index INTEGER NOT NULL,
                    log_index INTEGER NOT NULL,
                    sender TEXT NOT NULL,
                    recipient TEXT NOT NULL,
                    amount0 TEXT NOT NULL,
                    amount1 TEXT NOT NULL,
                    UNIQUE(chain_id, transaction_hash, log_index)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool_snapshot" (
                    chain_id INTEGER NOT NULL,
                    pool_identifier TEXT NOT NULL,
                    dex_name TEXT NOT NULL,
                    block BIGINT NOT NULL,
                    transaction_index INTEGER NOT NULL,
                    log_index INTEGER NOT NULL,
                    transaction_hash TEXT NOT NULL,
                    current_tick INTEGER NOT NULL,
                    price_sqrt_ratio_x96 NUMERIC NOT NULL,
                    liquidity NUMERIC NOT NULL,
                    protocol_fees_token0 NUMERIC NOT NULL,
                    protocol_fees_token1 NUMERIC NOT NULL,
                    fee_protocol SMALLINT NOT NULL,
                    fee_protocol0_basis_points INTEGER,
                    fee_protocol1_basis_points INTEGER,
                    fee_growth_global_0 NUMERIC NOT NULL,
                    fee_growth_global_1 NUMERIC NOT NULL,
                    total_amount0_deposited NUMERIC NOT NULL,
                    total_amount1_deposited NUMERIC NOT NULL,
                    total_amount0_collected NUMERIC NOT NULL,
                    total_amount1_collected NUMERIC NOT NULL,
                    total_swaps INTEGER NOT NULL,
                    total_mints INTEGER NOT NULL,
                    total_burns INTEGER NOT NULL,
                    total_fee_collects INTEGER NOT NULL,
                    total_flashes INTEGER NOT NULL,
                    liquidity_utilization_rate DOUBLE PRECISION,
                    validation_state TEXT NOT NULL DEFAULT 'replay' CHECK (validation_state IN ('on_chain', 'replay', 'invalid')),
                    PRIMARY KEY (chain_id, pool_identifier, block, transaction_index, log_index)
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool_position" (
                    chain_id INTEGER NOT NULL,
                    pool_identifier TEXT NOT NULL,
                    snapshot_block BIGINT NOT NULL,
                    snapshot_transaction_index INTEGER NOT NULL,
                    snapshot_log_index INTEGER NOT NULL,
                    owner TEXT NOT NULL,
                    tick_lower INTEGER NOT NULL,
                    tick_upper INTEGER NOT NULL,
                    liquidity NUMERIC NOT NULL,
                    fee_growth_inside_0_last NUMERIC NOT NULL,
                    fee_growth_inside_1_last NUMERIC NOT NULL,
                    tokens_owed_0 NUMERIC NOT NULL,
                    tokens_owed_1 NUMERIC NOT NULL,
                    total_amount0_deposited NUMERIC,
                    total_amount1_deposited NUMERIC,
                    total_amount0_collected NUMERIC,
                    total_amount1_collected NUMERIC,
                    PRIMARY KEY (chain_id, pool_identifier, snapshot_block, snapshot_transaction_index, snapshot_log_index, owner, tick_lower, tick_upper),
                    FOREIGN KEY (chain_id, pool_identifier, snapshot_block, snapshot_transaction_index, snapshot_log_index)
                        REFERENCES {schema}.pool_snapshot(chain_id, pool_identifier, block, transaction_index, log_index) ON DELETE CASCADE
                )
                "#
            ),
            format!(
                r#"
                CREATE TABLE {schema}."pool_tick" (
                    chain_id INTEGER NOT NULL,
                    pool_identifier TEXT NOT NULL,
                    snapshot_block BIGINT NOT NULL,
                    snapshot_transaction_index INTEGER NOT NULL,
                    snapshot_log_index INTEGER NOT NULL,
                    tick_value INTEGER NOT NULL,
                    liquidity_gross NUMERIC NOT NULL,
                    liquidity_net NUMERIC NOT NULL,
                    fee_growth_outside_0 NUMERIC NOT NULL,
                    fee_growth_outside_1 NUMERIC NOT NULL,
                    initialized BOOLEAN NOT NULL,
                    last_updated_block BIGINT NOT NULL,
                    PRIMARY KEY (chain_id, pool_identifier, snapshot_block, snapshot_transaction_index, snapshot_log_index, tick_value),
                    FOREIGN KEY (chain_id, pool_identifier, snapshot_block, snapshot_transaction_index, snapshot_log_index)
                        REFERENCES {schema}.pool_snapshot(chain_id, pool_identifier, block, transaction_index, log_index) ON DELETE CASCADE
                )
                "#
            ),
        ];

        for statement in statements {
            execute_schema_statement(pool, statement).await?;
        }

        Ok(())
    }

    async fn insert_pool_swap_event(
        pool: &PgPool,
        schema: &str,
        chain_id: u32,
        pool_identifier: &PoolIdentifier,
        block: u64,
    ) -> anyhow::Result<()> {
        sqlx::query(AssertSqlSafe(format!(
            r#"
            INSERT INTO {schema}."pool_swap_event" (
                chain_id, pool_identifier, dex_name, block, transaction_hash, transaction_index,
                log_index, sender, recipient, sqrt_price_x96, liquidity, tick, amount0, amount1
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
            "#
        )))
        .bind(chain_id as i32)
        .bind(pool_identifier.to_string())
        .bind(DexType::UniswapV3.to_string())
        .bind(block as i64)
        .bind("0x000000000000000000000000000000000000000000000000000000000000000c")
        .bind(0_i32)
        .bind(0_i32)
        .bind("0x1111111111111111111111111111111111111111")
        .bind("0x2222222222222222222222222222222222222222")
        .bind("79228162514264337593543950336")
        .bind("1000000")
        .bind(0_i32)
        .bind("-1000000000000000000")
        .bind("2000000")
        .execute(pool)
        .await?;
        Ok(())
    }

    async fn insert_block_without_timestamp(
        pool: &PgPool,
        schema: &str,
        chain_id: u32,
        number: u64,
    ) -> anyhow::Result<()> {
        sqlx::query(AssertSqlSafe(format!(
            r#"
            INSERT INTO {schema}."block" (
                chain_id, number, hash, parent_hash, miner, gas_limit, gas_used, timestamp
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, NULL)
            "#
        )))
        .bind(chain_id as i32)
        .bind(number as i64)
        .bind(format!("0x{number:064x}"))
        .bind("0x0")
        .bind("0x0000000000000000000000000000000000000000")
        .bind(30_000_000_i64)
        .bind(21_000_i64)
        .execute(pool)
        .await?;
        Ok(())
    }

    async fn drop_cache_test_schema(pool: &PgPool, schema: &str) -> anyhow::Result<()> {
        execute_schema_statement(pool, format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await
    }

    async fn execute_schema_statement(pool: &PgPool, statement: String) -> anyhow::Result<()> {
        sqlx::query(AssertSqlSafe(statement)).execute(pool).await?;
        Ok(())
    }

    fn cache_test_schema_name() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock must be after UNIX epoch")
            .as_nanos();

        format!("nt_blockchain_cache_test_{}_{}", std::process::id(), nanos)
    }

    fn arbitrum() -> SharedChain {
        let Some(chain) = Chain::from_chain_id(42161) else {
            panic!("Arbitrum chain must exist in model definitions");
        };

        Arc::new(chain.clone())
    }

    fn uniswap_v3(chain: &SharedChain) -> SharedDex {
        Arc::new(Dex::new(
            (**chain).clone(),
            DexType::UniswapV3,
            "0x1F98431c8aD98523631AE4a59f267346ea31F984",
            0,
            AmmType::CLAMM,
            "PoolCreated",
            "Swap",
            "Mint",
            "Burn",
            "Collect",
        ))
    }

    fn pancakeswap_v3(chain: &SharedChain) -> SharedDex {
        Arc::new(Dex::new(
            (**chain).clone(),
            DexType::PancakeSwapV3,
            "0x0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865",
            0,
            AmmType::CLAMM,
            "PoolCreated",
            "Swap",
            "Mint",
            "Burn",
            "Collect",
        ))
    }

    fn weth(chain: &SharedChain) -> Token {
        Token::new(
            Arc::clone(chain),
            address!("0x82aF49447D8a07e3bd95BD0d56f35241523fBab1"),
            "Wrapped Ether".to_string(),
            "WETH".to_string(),
            18,
        )
    }

    fn usdc(chain: &SharedChain) -> Token {
        Token::new(
            Arc::clone(chain),
            address!("0xFF970A61A04b1cA14834A43f5dE4533eBDDB5CC8"),
            "USD Coin".to_string(),
            "USDC".to_string(),
            6,
        )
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
}
