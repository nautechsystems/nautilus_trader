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

//! Redis-backed cache database for the system.
//!
//! # Architecture
//!
//! Uses two Redis connections with distinct roles:
//! - **READ** (`self.con`): synchronous queries (`keys`, `read`, `load_all`),
//!   owned by the main struct.
//! - **WRITE**: owned by a background task on `get_runtime()`, receives
//!   commands via an unbounded `tokio::sync::mpsc` channel.
//!
//! All write operations (`insert`, `update`, `delete`, `flush`) are routed
//! through the command channel so they execute on the WRITE connection. This
//! avoids cross-runtime I/O issues since the WRITE connection is always
//! created on the Nautilus runtime.
//!
//! Synchronous callers (`close`, `flushdb_sync`) use `std::sync::mpsc` reply
//! channels to wait for the background task. `close` requests cancellation
//! after five seconds without write progress. Pending writes may not have
//! been persisted. On the Nautilus runtime, both calls use
//! `block_in_place` to let other tasks run while the caller waits.

use std::{
    collections::VecDeque,
    fmt::{Debug, Write as _},
    ops::ControlFlow,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use base64::{Engine, prelude::BASE64_STANDARD};
use bytes::Bytes;
#[cfg(feature = "defi")]
use nautilus_common::defi::cache::InstrumentMigration;
use nautilus_common::{
    cache::{
        CacheConfig,
        database::{
            CacheDatabaseAdapter, CacheDatabaseFactory, CacheMap, POSITION_OMS_KEY_PREFIX,
            register_loaded_currencies,
        },
    },
    enums::SerializationEncoding,
    live::{block_on_nautilus_with, get_runtime},
    logging::{log_task_awaiting, log_task_started, log_task_stopped},
    signal::Signal,
};
use nautilus_core::{UUID4, UnixNanos, correctness::check_slice_not_empty};
use nautilus_cryptography::providers::install_cryptographic_provider;
use nautilus_model::{
    accounts::AccountAny,
    data::{
        Bar, CustomData, DataType, FundingRateUpdate, HasTsInit, InstrumentClose, QuoteTick,
        TradeTick,
    },
    events::{
        AccountState, OrderEventAny, OrderFilled, OrderSnapshot,
        position::snapshot::PositionSnapshot,
    },
    identifiers::{
        AccountId, ActorId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId,
        TraderId, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny, SyntheticInstrument},
    orderbook::OrderBook,
    orders::{Order, OrderAny},
    position::Position,
    types::{Currency, Money, Price},
};
use redis::{
    AsyncCommands, ExistenceCheck, Pipeline, RedisResult, SetOptions, aio::ConnectionManager,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ustr::Ustr;

use super::{ORDER_ACTIVATIONS, REDIS_DELIMITER, REDIS_FLUSHDB, flush_redis, get_index_key};
use crate::redis::{
    RedisConnectionConfig, create_redis_connection,
    queries::{
        CurrencyRecord, DatabaseQueries, INDEX_POSITIONS_REPLAY_SOURCE, OrderActivationRecord,
        POSITION_SNAPSHOTS_PREFIX, account_key,
    },
};

// Task and connection names
const CACHE_READ: &str = "cache-read";
const CACHE_WRITE: &str = "cache-write";
const CACHE_PROCESS: &str = "cache-process";
const CACHE_WRITE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

// Error constants
const FAILED_TX_CHANNEL: &str = "Failed to send to channel";

// Collection keys
const INDEX: &str = "index";
const GENERAL: &str = "general";
const CURRENCIES: &str = "currencies";
const INSTRUMENTS: &str = "instruments";
const INSTRUMENT_CLOSES: &str = "instrument_closes";
const SYNTHETICS: &str = "synthetics";
const ACCOUNTS: &str = "accounts";
const ORDERS: &str = "orders";
const POSITIONS: &str = "positions";
const ACTORS: &str = "actors";
const STRATEGIES: &str = "strategies";
const SNAPSHOTS: &str = "snapshots";
const HEALTH: &str = "health";
const CUSTOM: &str = "custom";

// Index keys
const INDEX_ORDER_IDS: &str = "index:order_ids";
const INDEX_ORDER_POSITION: &str = "index:order_position";
const INDEX_ORDER_CLIENT: &str = "index:order_client";
const INDEX_ORDERS: &str = "index:orders";
const INDEX_ORDERS_OPEN: &str = "index:orders_open";
const INDEX_ORDERS_CLOSED: &str = "index:orders_closed";
const INDEX_ORDERS_EMULATED: &str = "index:orders_emulated";
const INDEX_ORDERS_INFLIGHT: &str = "index:orders_inflight";
const INDEX_POSITIONS: &str = "index:positions";
const INDEX_POSITIONS_OPEN: &str = "index:positions_open";
const INDEX_POSITIONS_CLOSED: &str = "index:positions_closed";

/// Configuration for a Redis-backed cache database.
///
/// Redis 6.2 or higher is required for correct operation.
#[cfg_attr(
    feature = "python",
    expect(
        clippy::unsafe_derive_deserialize,
        reason = "config deserializes plain fields; unsafe methods come from generated PyO3 integration"
    )
)]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.infrastructure", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.infrastructure")
)]
pub struct RedisCacheConfig {
    /// The Redis host address. If `None`, `127.0.0.1` is used.
    pub host: Option<String>,
    /// The Redis port. If `None`, `6379` is used.
    pub port: Option<u16>,
    /// The Redis account username.
    pub username: Option<String>,
    /// The Redis account password.
    pub password: Option<String>,
    /// If Redis should use an SSL-enabled connection.
    pub ssl: bool,
    /// The timeout (in seconds) to wait for a new connection.
    pub connection_timeout: u16,
    /// The timeout (in seconds) to wait for a response.
    pub response_timeout: u16,
    /// The number of retry attempts with exponential backoff for connection attempts.
    pub number_of_retries: usize,
    /// The base value for exponential backoff calculation.
    pub exponent_base: u64,
    /// The maximum delay between retry attempts (in seconds).
    pub max_delay: u64,
    /// The multiplication factor for retry delay calculation.
    pub factor: u64,
}

impl Debug for RedisCacheConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted = self.password.as_ref().map(|_| "***");
        f.debug_struct(stringify!(RedisCacheConfig))
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &redacted)
            .field("ssl", &self.ssl)
            .field("connection_timeout", &self.connection_timeout)
            .field("response_timeout", &self.response_timeout)
            .field("number_of_retries", &self.number_of_retries)
            .field("exponent_base", &self.exponent_base)
            .field("max_delay", &self.max_delay)
            .field("factor", &self.factor)
            .finish()
    }
}

impl Default for RedisCacheConfig {
    fn default() -> Self {
        Self {
            host: None,
            port: None,
            username: None,
            password: None,
            ssl: false,
            connection_timeout: 20,
            response_timeout: 20,
            number_of_retries: 100,
            exponent_base: 2,
            max_delay: 1000,
            factor: 2,
        }
    }
}

impl RedisConnectionConfig for RedisCacheConfig {
    fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }

    fn port(&self) -> Option<u16> {
        self.port
    }

    fn username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    fn password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    fn ssl(&self) -> bool {
        self.ssl
    }

    fn connection_timeout(&self) -> u16 {
        self.connection_timeout
    }

    fn response_timeout(&self) -> u16 {
        self.response_timeout
    }

    fn number_of_retries(&self) -> usize {
        self.number_of_retries
    }

    fn exponent_base(&self) -> u64 {
        self.exponent_base
    }

    fn max_delay(&self) -> u64 {
        self.max_delay
    }

    fn factor(&self) -> u64 {
        self.factor
    }
}

/// A type of database operation.
#[derive(Clone, Debug)]
pub enum DatabaseOperation {
    #[cfg(feature = "defi")]
    Defi {
        codes: Vec<String>,
        references: Vec<Currency>,
        migration: Option<InstrumentMigration>,
        reply: SyncSender<anyhow::Result<()>>,
    },
    Insert,
    Update,
    UpdateOrder,
    UpdateOrderActivation,
    ReplaceList,
    WritePosition {
        position_id: PositionId,
        replace_fills: bool,
    },
    Delete,
    DeletePositionIndex,
    PurgeAccountEvents {
        ts_now: UnixNanos,
        lookback_secs: u64,
    },
    Flush(SyncSender<RedisResult<()>>),
    Close,
}

/// Represents a database command to be performed which may be executed in a task.
#[derive(Clone, Debug)]
pub struct DatabaseCommand {
    /// The database operation type.
    pub op_type: DatabaseOperation,
    /// The primary key for the operation.
    pub key: Option<String>,
    /// The data payload for the operation.
    pub payload: Option<Vec<Bytes>>,
    /// The currencies the payload references, stored with it unless the database holds them.
    pub currencies: Vec<Currency>,
}

impl DatabaseCommand {
    /// Creates a new [`DatabaseCommand`] instance.
    #[must_use]
    pub const fn new(op_type: DatabaseOperation, key: String, payload: Option<Vec<Bytes>>) -> Self {
        Self {
            op_type,
            key: Some(key),
            payload,
            currencies: Vec::new(),
        }
    }

    /// Initialize a `Close` database command, this is meant to close the database cache channel.
    #[must_use]
    pub const fn close() -> Self {
        Self {
            op_type: DatabaseOperation::Close,
            key: None,
            payload: None,
            currencies: Vec::new(),
        }
    }
}

pub struct RedisCacheDatabase {
    pub con: ConnectionManager,
    pub trader_id: TraderId,
    pub trader_key: String,
    pub encoding: SerializationEncoding,
    pub bulk_read_batch_size: Option<usize>,
    timestamps_as_iso8601: bool,
    tx: tokio::sync::mpsc::UnboundedSender<DatabaseCommand>,
    handle: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    shutdown_progress: Arc<OnceLock<Mutex<Instant>>>,
}

impl Debug for RedisCacheDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(RedisCacheDatabase))
            .field("trader_id", &self.trader_id)
            .field("encoding", &self.encoding)
            .finish_non_exhaustive()
    }
}

impl RedisCacheDatabase {
    /// Creates a Redis cache database from cache behavior and Redis connection settings.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Establishing the Redis connection fails.
    /// - The command processing task cannot be spawned.
    pub async fn new(
        trader_id: TraderId,
        instance_id: UUID4,
        config: CacheConfig,
        database: RedisCacheConfig,
    ) -> anyhow::Result<Self> {
        install_cryptographic_provider();

        let con = create_redis_connection(CACHE_READ, &database).await?;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<DatabaseCommand>();
        let trader_key = get_trader_key(trader_id, instance_id, &config);
        let trader_key_clone = trader_key.clone();
        let encoding = config.encoding;
        let bulk_read_batch_size = config.bulk_read_batch_size;
        let timestamps_as_iso8601 = config.timestamps_as_iso8601;
        let shutdown_progress = Arc::new(OnceLock::new());
        let shutdown_progress_writer = Arc::clone(&shutdown_progress);

        let handle = get_runtime().spawn(async move {
            process_commands(
                rx,
                trader_key_clone,
                config,
                database,
                shutdown_progress_writer,
            )
            .await
        });

        Ok(Self {
            con,
            trader_id,
            trader_key,
            encoding,
            bulk_read_batch_size,
            timestamps_as_iso8601,
            tx,
            handle: Some(handle),
            shutdown_progress,
        })
    }

    #[must_use]
    pub const fn get_encoding(&self) -> SerializationEncoding {
        self.encoding
    }

    #[must_use]
    pub fn get_trader_key(&self) -> &str {
        &self.trader_key
    }

    /// Closes the cache writer and logs an error if the drain fails or stalls.
    pub fn close(&mut self) {
        if let Err(e) = self.close_writer() {
            log::error!("Failed to close Redis cache writer: {e:#}");
        }
    }

    fn close_writer(&mut self) -> anyhow::Result<()> {
        log::debug!("Closing");

        let Some(handle) = self.handle.take() else {
            log::debug!("Already closed");
            return Ok(());
        };

        let progress = self
            .shutdown_progress
            .get_or_init(|| Mutex::new(Instant::now()));

        if let Err(e) = self.tx.send(DatabaseCommand::close()) {
            log::debug!("Error sending close command: {e:?}");
        }

        log_task_awaiting(CACHE_PROCESS);

        let joined = match wait_for_writer(handle, progress) {
            Ok(joined) => joined,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Reject subsequent writes even before the runtime drops the aborted receiver.
                (self.tx, _) = tokio::sync::mpsc::unbounded_channel();
                anyhow::bail!(
                    "Redis cache writer made no progress for {CACHE_WRITE_SHUTDOWN_TIMEOUT:?} during shutdown, pending writes may not have been persisted"
                );
            }
            Err(e) => {
                return Err(e).context("failed to receive Redis cache writer shutdown result");
            }
        };

        joined?;

        log::debug!("Closed");
        Ok(())
    }

    pub async fn flushdb(&mut self) {
        if let Err(e) = redis::cmd(REDIS_FLUSHDB)
            .query_async::<()>(&mut self.con)
            .await
        {
            log::error!("Failed to flush database: {e:?}");
        }
    }

    /// Sends a flush command through the background task channel and blocks
    /// until it completes. Safe to call from any runtime context.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The Redis `FLUSHDB` command fails.
    /// - The command channel is closed or the reply is lost.
    pub fn flushdb_sync(&self) -> anyhow::Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let cmd = DatabaseCommand {
            op_type: DatabaseOperation::Flush(reply_tx),
            key: None,
            payload: None,
            currencies: Vec::new(),
        };
        self.tx
            .send(cmd)
            .map_err(|e| anyhow::anyhow!("{FAILED_TX_CHANNEL}: {e}"))?;
        blocking_recv(&reply_rx)
            .context("failed to receive Redis flush result")?
            .context("failed to flush Redis database")
    }

    /// Retrieves all keys matching the given `pattern` from Redis for this trader.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying Redis scan operation fails.
    pub async fn keys(&mut self, pattern: &str) -> anyhow::Result<Vec<String>> {
        let pattern = format!("{}{REDIS_DELIMITER}{pattern}", self.trader_key);
        DatabaseQueries::scan_keys(&mut self.con, pattern).await
    }

    /// Reads the value(s) associated with `key` for this trader from Redis.
    ///
    /// Raw account lists include any recovery checkpoint. Use [`CacheDatabaseAdapter::load_account`]
    /// to restore account state.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying Redis read operation fails.
    pub async fn read(&mut self, key: &str) -> anyhow::Result<Vec<Bytes>> {
        DatabaseQueries::read(&self.con, &self.trader_key, key).await
    }

    /// Reads multiple values using bulk operations for efficiency.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying Redis read operation fails.
    pub async fn read_bulk(&mut self, keys: &[String]) -> anyhow::Result<Vec<Option<Bytes>>> {
        match self.bulk_read_batch_size {
            Some(batch_size) => {
                DatabaseQueries::read_bulk_batched(&self.con, keys, batch_size).await
            }
            None => DatabaseQueries::read_bulk(&self.con, keys).await,
        }
    }

    /// Loads custom data from Redis matching the given `data_type` (blocking).
    ///
    /// Spawns the async query on the global Nautilus runtime and blocks until
    /// the result arrives via a channel. Safe from any thread context (Python,
    /// test runtimes, plain threads).
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or the reply channel is closed.
    pub fn load_custom_data(&self, data_type: &DataType) -> anyhow::Result<Vec<CustomData>> {
        let con = self.con.clone();
        let trader_key = self.trader_key.clone();
        let data_type = data_type.clone();
        let batch_size = self.bulk_read_batch_size.unwrap_or(usize::MAX);
        let (tx, rx) = mpsc::channel();

        get_runtime().spawn(async move {
            let result = DatabaseQueries::load_custom_data_batched(
                &con,
                &trader_key,
                &data_type,
                batch_size,
            )
            .await;

            if let Err(e) = tx.send(result) {
                log::error!("Failed to send custom data result for '{data_type}': {e:?}");
            }
        });

        blocking_recv(&rx).map_err(|e| anyhow::anyhow!("load_custom_data channel closed: {e}"))?
    }

    /// Sends an insert command for `key` with optional `payload` to Redis via the background task.
    ///
    /// # Errors
    ///
    /// Returns an error if the command cannot be sent to the background task channel.
    pub fn insert(&self, key: String, payload: Option<Vec<Bytes>>) -> anyhow::Result<()> {
        let operation = payload
            .as_deref()
            .and_then(|payload| self.replay_snapshot_position_id(&key, payload))
            .map_or(DatabaseOperation::Insert, |position_id| {
                DatabaseOperation::WritePosition {
                    position_id,
                    replace_fills: false,
                }
            });

        let op = DatabaseCommand::new(operation, key, payload);
        match self.tx.send(op) {
            Ok(()) => Ok(()),
            Err(e) => anyhow::bail!("{FAILED_TX_CHANNEL}: {e}"),
        }
    }

    fn replay_snapshot_position_id(&self, key: &str, payload: &[Bytes]) -> Option<PositionId> {
        let position_id = key.strip_prefix(POSITION_SNAPSHOTS_PREFIX)?;
        let snapshot: Value =
            DatabaseQueries::deserialize_payload(self.encoding, payload.first()?).ok()?;
        snapshot
            .get("replay_state")
            .filter(|state| !state.is_null())?;
        PositionId::new_checked(position_id).ok()
    }

    /// Stores custom data in Redis (key format: `custom:<ts_init_020>:<uuid>`, value: full JSON).
    ///
    /// Uses the registered JSON format independently of cache encoding and timestamp options.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails or the insert command cannot be sent.
    pub fn add_custom_data(&self, data: &CustomData) -> anyhow::Result<()> {
        let json_bytes = serde_json::to_vec(data)
            .map_err(|e| anyhow::anyhow!("CustomData serialization failed: {e}"))?;
        let ts_init = data.ts_init().as_u64();
        let key = format!(
            "{CUSTOM}{REDIS_DELIMITER}{:020}{REDIS_DELIMITER}{}",
            ts_init,
            UUID4::new()
        );
        self.insert(key, Some(vec![Bytes::from(json_bytes)]))
    }

    fn serialize_payload<T: Serialize>(&self, payload: &T) -> anyhow::Result<Vec<u8>> {
        DatabaseQueries::serialize_payload_with_timestamps(
            self.encoding,
            payload,
            self.timestamps_as_iso8601,
        )
    }

    #[cfg(feature = "defi")]
    fn write_defi(
        &self,
        key: String,
        codes: Vec<String>,
        payloads: Vec<Bytes>,
        references: Vec<Currency>,
        migration: Option<InstrumentMigration>,
    ) -> anyhow::Result<()> {
        let (reply, receiver) = mpsc::sync_channel(1);

        let command = DatabaseCommand::new(
            DatabaseOperation::Defi {
                codes,
                references,
                migration,
                reply,
            },
            key,
            Some(payloads),
        );

        self.tx.send(command)?;
        blocking_recv(&receiver)?
    }

    /// Sends an update command for `key` with optional `payload` to Redis via the background task.
    ///
    /// # Errors
    ///
    /// Returns an error if the command cannot be sent to the background task channel.
    pub fn update(&mut self, key: String, payload: Option<Vec<Bytes>>) -> anyhow::Result<()> {
        let op = DatabaseCommand::new(DatabaseOperation::Update, key, payload);
        match self.tx.send(op) {
            Ok(()) => Ok(()),
            Err(e) => anyhow::bail!("{FAILED_TX_CHANNEL}: {e}"),
        }
    }

    /// Sends a delete command for `key` with optional `payload` to Redis via the background task.
    ///
    /// # Errors
    ///
    /// Returns an error if the command cannot be sent to the background task channel.
    pub fn delete(&mut self, key: String, payload: Option<Vec<Bytes>>) -> anyhow::Result<()> {
        let op = DatabaseCommand::new(DatabaseOperation::Delete, key, payload);
        match self.tx.send(op) {
            Ok(()) => Ok(()),
            Err(e) => anyhow::bail!("{FAILED_TX_CHANNEL}: {e}"),
        }
    }

    /// Delete the given order from the database with full index cleanup.
    ///
    /// # Errors
    ///
    /// Returns an error if the command cannot be sent to the background task channel.
    pub fn delete_order(&self, client_order_id: &ClientOrderId) -> anyhow::Result<()> {
        let order_id_bytes = Bytes::from(client_order_id.to_string());

        // Delete the order itself
        let key = format!("{ORDERS}{REDIS_DELIMITER}{client_order_id}");
        let op = DatabaseCommand::new(DatabaseOperation::Delete, key, None);
        self.tx
            .send(op)
            .map_err(|e| anyhow::anyhow!("Failed to send delete order command: {e}"))?;

        self.delete_key(format!(
            "{SNAPSHOTS}{REDIS_DELIMITER}{ORDERS}{REDIS_DELIMITER}{client_order_id}"
        ))?;

        // Delete from all order indexes
        let index_keys = [
            INDEX_ORDER_IDS,
            INDEX_ORDERS,
            INDEX_ORDERS_OPEN,
            INDEX_ORDERS_CLOSED,
            INDEX_ORDERS_EMULATED,
            INDEX_ORDERS_INFLIGHT,
        ];

        for index_key in &index_keys {
            let key = (*index_key).to_string();
            let payload = vec![order_id_bytes.clone()];
            let op = DatabaseCommand::new(DatabaseOperation::Delete, key, Some(payload));
            self.tx
                .send(op)
                .map_err(|e| anyhow::anyhow!("Failed to send delete order index command: {e}"))?;
        }

        // Delete from hash indexes
        let hash_indexes = [INDEX_ORDER_POSITION, INDEX_ORDER_CLIENT];
        for index_key in &hash_indexes {
            let key = (*index_key).to_string();
            let payload = vec![order_id_bytes.clone()];
            let op = DatabaseCommand::new(DatabaseOperation::Delete, key, Some(payload));
            self.tx.send(op).map_err(|e| {
                anyhow::anyhow!("Failed to send delete order hash index command: {e}")
            })?;
        }

        Ok(())
    }

    /// Delete the given position from the database with full index cleanup.
    ///
    /// # Errors
    ///
    /// Returns an error if the command cannot be sent to the background task channel.
    pub fn delete_position(&self, position_id: &PositionId) -> anyhow::Result<()> {
        let position_id_bytes = Bytes::from(position_id.to_string());

        // Delete the position itself
        let key = format!("{POSITIONS}{REDIS_DELIMITER}{position_id}");
        let op = DatabaseCommand::new(DatabaseOperation::Delete, key, None);
        self.tx
            .send(op)
            .map_err(|e| anyhow::anyhow!("Failed to send delete position command: {e}"))?;

        self.delete_key(format!("{POSITION_SNAPSHOTS_PREFIX}{position_id}"))?;
        self.delete_key(format!(
            "{GENERAL}{REDIS_DELIMITER}{POSITION_OMS_KEY_PREFIX}{position_id}"
        ))?;

        // Delete from all position indexes
        let index_keys = [
            INDEX_POSITIONS,
            INDEX_POSITIONS_OPEN,
            INDEX_POSITIONS_CLOSED,
            INDEX_POSITIONS_REPLAY_SOURCE,
        ];

        for index_key in &index_keys {
            let key = (*index_key).to_string();
            let payload = vec![position_id_bytes.clone()];
            let op = DatabaseCommand::new(DatabaseOperation::Delete, key, Some(payload));
            self.tx.send(op).map_err(|e| {
                anyhow::anyhow!("Failed to send delete position index command: {e}")
            })?;
        }

        self.tx
            .send(DatabaseCommand::new(
                DatabaseOperation::DeletePositionIndex,
                INDEX_ORDER_POSITION.to_string(),
                Some(vec![position_id_bytes]),
            ))
            .map_err(|e| anyhow::anyhow!("Failed to send delete position mapping command: {e}"))?;

        Ok(())
    }

    fn delete_key(&self, key: String) -> anyhow::Result<()> {
        self.tx
            .send(DatabaseCommand::new(DatabaseOperation::Delete, key, None))
            .map_err(|e| anyhow::anyhow!("Failed to send delete command: {e}"))
    }

    /// Logs an individual account-event deletion request. Use persisted account purging to remove
    /// expired events.
    ///
    /// Always returns success.
    #[expect(
        clippy::missing_errors_doc,
        reason = "individual account-event deletion is a logged no-op"
    )]
    pub fn delete_account_event(
        &self,
        account_id: &AccountId,
        event_id: &str,
    ) -> anyhow::Result<()> {
        log::warn!(
            "Individual Redis account-event deletion is unavailable, {account_id}: {event_id}"
        );
        Ok(())
    }

    fn account_event_command(
        &self,
        account_id: AccountId,
        operation: DatabaseOperation,
    ) -> anyhow::Result<()> {
        self.tx
            .send(DatabaseCommand::new(
                operation,
                format!("{ACCOUNTS}{REDIS_DELIMITER}{account_id}"),
                None,
            ))
            .map_err(|e| anyhow::anyhow!("{FAILED_TX_CHANNEL}: {e}"))
    }
}

fn blocking_recv<T>(rx: &mpsc::Receiver<T>) -> Result<T, mpsc::RecvError> {
    block_for_redis_reply(|| rx.recv())
}

/// Waits for a reply, handing off the worker first when called from the Nautilus runtime.
///
/// The check is whether a runtime handle is current, not whether this thread is a runtime worker.
/// Both branches block the caller, so a caller that must not block, such as a live node driven by
/// a host event loop, cannot use these paths at all and is rejected before it reaches them.
fn block_for_redis_reply<T>(receive: impl FnOnce() -> T) -> T {
    let on_nautilus_runtime =
        tokio::runtime::Handle::try_current().is_ok_and(|h| h.id() == get_runtime().handle().id());

    if on_nautilus_runtime {
        tokio::task::block_in_place(receive)
    } else {
        receive()
    }
}

fn wait_for_writer(
    handle: tokio::task::JoinHandle<anyhow::Result<()>>,
    progress: &Mutex<Instant>,
) -> Result<anyhow::Result<()>, mpsc::RecvTimeoutError> {
    let abort = handle.abort_handle();
    let (tx, rx) = mpsc::sync_channel(1);

    get_runtime().spawn(async move {
        let result = handle
            .await
            .context("Redis cache writer stopped unexpectedly")
            .flatten();
        let _ = tx.send(result);
    });

    let result = block_for_redis_reply(|| recv_until_writer_stalls(&rx, progress));

    if matches!(result, Err(mpsc::RecvTimeoutError::Timeout)) {
        abort.abort();
    }

    result
}

fn recv_until_writer_stalls<T>(
    rx: &mpsc::Receiver<T>,
    progress: &Mutex<Instant>,
) -> Result<T, mpsc::RecvTimeoutError> {
    loop {
        let remaining = CACHE_WRITE_SHUTDOWN_TIMEOUT.saturating_sub(
            progress
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .elapsed(),
        );
        let result = rx.recv_timeout(remaining);
        if !matches!(result, Err(mpsc::RecvTimeoutError::Timeout)) || remaining.is_zero() {
            return result;
        }
    }
}

async fn process_commands(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<DatabaseCommand>,
    trader_key: String,
    config: CacheConfig,
    database: RedisCacheConfig,
    shutdown_progress: Arc<OnceLock<Mutex<Instant>>>,
) -> anyhow::Result<()> {
    log_task_started(CACHE_PROCESS);

    let con = create_redis_connection(CACHE_WRITE, &database)
        .await
        .inspect_err(|e| log::error!("Error in task '{CACHE_PROCESS}': {e}"))
        .context("Failed to start Redis cache writer")?;

    let mut writer = CacheWriter {
        con,
        shutdown_progress,
        shutdown_error: None,
    };

    // Buffering
    let mut buffer: VecDeque<DatabaseCommand> = VecDeque::new();
    let buffer_interval = Duration::from_millis(config.buffer_interval_ms.unwrap_or(0) as u64);

    // A sleep used to trigger periodic flushing of the buffer.
    // When `buffer_interval` is zero we skip using the timer and flush immediately
    // after every message.
    let flush_timer = tokio::time::sleep(buffer_interval);
    tokio::pin!(flush_timer);

    // Continue to receive and handle messages until channel is hung up
    loop {
        tokio::select! {
            maybe_cmd = rx.recv() => {
                let result = handle_command(
                    maybe_cmd,
                    &mut buffer,
                    buffer_interval,
                    &mut writer,
                    &trader_key,
                    &config,
                ).await;

                if result.is_break() {
                    break;
                }
            }
            () = &mut flush_timer, if !buffer_interval.is_zero() => {
                flush_buffer(
                    &mut buffer,
                    &mut writer,
                    &trader_key,
                    &config,
                    &mut flush_timer,
                    buffer_interval,
                ).await;
            }
        }
    }

    // Drain any remaining messages
    if !buffer.is_empty() {
        drain_buffer(&mut writer, &trader_key, &config, &mut buffer).await;
    }

    log_task_stopped(CACHE_PROCESS);
    writer
        .shutdown_error
        .map_or(Ok(()), Err)
        .context("Redis cache writer failed to persist pending writes")
}

struct CacheWriter {
    con: ConnectionManager,
    shutdown_progress: Arc<OnceLock<Mutex<Instant>>>,
    shutdown_error: Option<anyhow::Error>,
}

impl CacheWriter {
    async fn write_pipeline(&mut self, pipe: &Pipeline) -> anyhow::Result<()> {
        // Skip MULTI and queued-command replies to inspect EXEC before Redis decodes the pipeline.
        let mut response = self
            .con
            .send_packed_commands(pipe, pipe.len() + 1, 1)
            .await?;

        let replies = match response.pop() {
            Some(redis::Value::Array(replies)) => replies,
            Some(redis::Value::ServerError(e)) => return Err(redis::RedisError::from(e).into()),
            _ => anyhow::bail!("Redis cache transaction returned no write results"),
        };

        if replies
            .iter()
            .any(|reply| !matches!(reply, redis::Value::ServerError(_)))
        {
            self.record_progress();
        }

        let mut first_error = None;

        for (index, reply) in replies.into_iter().enumerate() {
            if let redis::Value::ServerError(e) = reply {
                let error = anyhow::Error::new(redis::RedisError::from(e))
                    .context(format!("Redis cache transaction command {index} failed"));

                if first_error.is_some() {
                    log::error!("{error:#}");
                } else {
                    first_error = Some(error);
                }
            }
        }

        first_error.map_or(Ok(()), Err)
    }

    fn record_progress(&self) {
        if let Some(progress) = self.shutdown_progress.get() {
            *progress.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        }
    }

    fn record_error(&mut self, e: anyhow::Error) {
        log::error!("{e:#}");

        if self.shutdown_progress.get().is_some() {
            self.shutdown_error.get_or_insert(e);
        }
    }

    fn record_result(&mut self, result: anyhow::Result<()>) {
        match result {
            Ok(()) => self.record_progress(),
            Err(e) => self.record_error(e),
        }
    }
}

async fn handle_command(
    maybe_cmd: Option<DatabaseCommand>,
    buffer: &mut VecDeque<DatabaseCommand>,
    buffer_interval: Duration,
    writer: &mut CacheWriter,
    trader_key: &str,
    config: &CacheConfig,
) -> ControlFlow<()> {
    let Some(cmd) = maybe_cmd else {
        log::debug!("Command channel closed");
        return ControlFlow::Break(());
    };

    log::trace!("Received {cmd:?}");

    match cmd.op_type {
        #[cfg(feature = "defi")]
        DatabaseOperation::Defi {
            codes,
            references,
            migration,
            reply,
        } => {
            if !buffer.is_empty() {
                drain_buffer(writer, trader_key, config, buffer).await;
            }

            let result = match (cmd.key, cmd.payload) {
                (Some(key), Some(payloads)) => {
                    DatabaseQueries::write_defi(
                        &mut writer.con,
                        trader_key,
                        config.encoding,
                        &key,
                        &codes,
                        &payloads,
                        &references,
                        migration.as_ref(),
                    )
                    .await
                }
                _ => Err(crate::defi::integrity_error("Missing DeFi write payload")),
            };

            let _ = reply.send(result);
            return ControlFlow::Continue(());
        }
        DatabaseOperation::Close => {
            return ControlFlow::Break(());
        }
        DatabaseOperation::Flush(reply_tx) => {
            if !buffer.is_empty() {
                drain_buffer(writer, trader_key, config, buffer).await;
            }

            let result = flush_redis(&mut writer.con).await;
            let _ = reply_tx.send(result);
            return ControlFlow::Continue(());
        }
        _ => {}
    }

    buffer.push_back(cmd);
    if buffer_interval.is_zero() {
        drain_buffer(writer, trader_key, config, buffer).await;
    }

    ControlFlow::Continue(())
}

async fn flush_buffer(
    buffer: &mut VecDeque<DatabaseCommand>,
    writer: &mut CacheWriter,
    trader_key: &str,
    config: &CacheConfig,
    flush_timer: &mut Pin<&mut tokio::time::Sleep>,
    buffer_interval: Duration,
) {
    if !buffer.is_empty() {
        drain_buffer(writer, trader_key, config, buffer).await;
    }
    flush_timer
        .as_mut()
        .reset(tokio::time::Instant::now() + buffer_interval);
}

async fn drain_buffer(
    writer: &mut CacheWriter,
    trader_key: &str,
    config: &CacheConfig,
    buffer: &mut VecDeque<DatabaseCommand>,
) {
    let mut pipe = redis::pipe();
    pipe.atomic();
    let mut has_pending_ops = false;

    for msg in buffer.drain(..) {
        let Some(key) = msg.key else {
            writer.record_error(anyhow::anyhow!("Null key found for message: {msg:?}"));
            continue;
        };

        let (collection, id) = match split_collection_key(&key) {
            Ok(parts) => parts,
            Err(e) => {
                writer.record_error(e);
                continue;
            }
        };

        if collection == ACCOUNTS
            && matches!(
                msg.op_type,
                DatabaseOperation::Insert
                    | DatabaseOperation::Update
                    | DatabaseOperation::PurgeAccountEvents { .. }
            )
        {
            flush_pending_pipeline(writer, &mut pipe, &mut has_pending_ops).await;
            let result = execute_account_command(
                writer,
                config,
                trader_key,
                id,
                msg.op_type,
                msg.payload,
                &msg.currencies,
            )
            .await
            .with_context(|| format!("Failed to persist account {id}"));
            writer.record_result(result);

            continue;
        }

        let key = format!("{trader_key}{REDIS_DELIMITER}{key}");

        match msg.op_type {
            DatabaseOperation::UpdateOrder | DatabaseOperation::DeletePositionIndex => {
                flush_pending_pipeline(writer, &mut pipe, &mut has_pending_ops).await;
                let result = execute_state_command(
                    writer,
                    trader_key,
                    config.encoding,
                    &key,
                    msg.op_type,
                    msg.payload,
                )
                .await;
                writer.record_result(result);
            }
            #[cfg(feature = "defi")]
            DatabaseOperation::Defi { .. } => unreachable!("DeFi writes execute before buffering"),
            DatabaseOperation::Close => panic!("Close command should not be drained"),
            DatabaseOperation::Flush(_) => panic!("Flush command should not be drained"),
            operation if msg.currencies.is_empty() => {
                match append_pipeline_command(
                    &mut pipe,
                    trader_key,
                    collection,
                    &key,
                    &operation,
                    msg.payload,
                ) {
                    Ok(()) => has_pending_ops = true,
                    Err(e) => writer.record_error(e),
                }
            }
            operation => {
                flush_pending_pipeline(writer, &mut pipe, &mut has_pending_ops).await;
                let result = match record_pipeline(
                    trader_key,
                    config.encoding,
                    collection,
                    &key,
                    &operation,
                    msg.payload,
                    &msg.currencies,
                ) {
                    Ok(record) => writer.write_pipeline(&record).await,
                    Err(e) => Err(e),
                };
                writer.record_result(result.with_context(|| format!("Failed to persist {key}")));
            }
        }
    }

    flush_pending_pipeline(writer, &mut pipe, &mut has_pending_ops).await;
}

async fn execute_account_command(
    writer: &mut CacheWriter,
    config: &CacheConfig,
    trader_key: &str,
    account_id: &str,
    operation: DatabaseOperation,
    payload: Option<Vec<Bytes>>,
    currencies: &[Currency],
) -> anyhow::Result<()> {
    let account = AccountKey::new(trader_key, AccountId::new_checked(account_id)?);

    let insert = match operation {
        DatabaseOperation::Insert => true,
        DatabaseOperation::Update => false,
        DatabaseOperation::PurgeAccountEvents {
            ts_now,
            lookback_secs,
        } => {
            return account
                .purge(writer, config, trader_key, ts_now, lookback_secs)
                .await;
        }
        _ => unreachable!("only account event operations are dispatched here"),
    };

    let payload = payload
        .as_deref()
        .and_then(<[_]>::first)
        .context("missing account event payload")?;
    account
        .append(
            writer,
            config.encoding,
            trader_key,
            payload,
            currencies,
            insert,
        )
        .await
}

struct AccountKey {
    key: String,
    id: AccountId,
}

impl AccountKey {
    fn new(trader_key: &str, id: AccountId) -> Self {
        Self {
            key: account_key(trader_key, id),
            id,
        }
    }

    async fn append(
        &self,
        writer: &mut CacheWriter,
        encoding: SerializationEncoding,
        trader_key: &str,
        payload: &Bytes,
        currencies: &[Currency],
        insert: bool,
    ) -> anyhow::Result<()> {
        let incoming = DatabaseQueries::account_event_id(encoding, payload, &self.key, self.id)?;
        let rows: Vec<Bytes> = writer.con.lrange(&self.key, -1, -1).await?;
        writer.record_progress();

        if let Some(last) = rows.first() {
            let event = DatabaseQueries::account_event_id(encoding, last, &self.key, self.id)?;
            if event == incoming {
                return Ok(());
            }
        }

        let mut pipe = redis::pipe();
        pipe.atomic();
        insert_missing_currencies(&mut pipe, trader_key, encoding, currencies)?;

        if insert {
            insert_list(&mut pipe, &self.key, payload);
        } else {
            update_list(&mut pipe, &self.key, payload);
        }

        writer.write_pipeline(&pipe).await
    }

    async fn purge(
        &self,
        writer: &mut CacheWriter,
        config: &CacheConfig,
        trader_key: &str,
        ts_now: UnixNanos,
        lookback_secs: u64,
    ) -> anyhow::Result<()> {
        let rows: Vec<Bytes> = writer.con.lrange(&self.key, 0, -1).await?;
        writer.record_progress();

        let compact = || {
            DatabaseQueries::compact_account_events(
                &rows,
                config,
                &self.key,
                self.id,
                ts_now,
                lookback_secs,
            )
        };

        let replacement = match compact() {
            Ok(replacement) => replacement,
            Err(e) => {
                register_persisted_currencies(
                    &writer.con,
                    trader_key,
                    config.encoding,
                    config.bulk_read_batch_size.unwrap_or(usize::MAX),
                    || writer.record_progress(),
                )
                .await
                .with_context(|| {
                    format!(
                        "Failed to load Redis currencies after account compaction failed: {e:#}"
                    )
                })?;

                compact()?
            }
        };

        if let Some(replacement) = replacement {
            let mut pipe = redis::pipe();
            pipe.atomic();
            replace_list(&mut pipe, &self.key, replacement);
            writer.write_pipeline(&pipe).await?;
        }

        Ok(())
    }
}

fn append_pipeline_command(
    pipe: &mut Pipeline,
    trader_key: &str,
    collection: &str,
    key: &str,
    operation: &DatabaseOperation,
    payload: Option<Vec<Bytes>>,
) -> anyhow::Result<()> {
    if matches!(operation, DatabaseOperation::Delete) {
        return delete(pipe, trader_key, collection, key, payload);
    }

    let payload = payload.ok_or_else(|| anyhow::anyhow!("Null `payload` for {operation:?}"))?;
    log::debug!("Processing {operation:?} for collection: {collection}, key: {key}");

    match operation {
        DatabaseOperation::Insert => insert(pipe, collection, key, &payload),
        DatabaseOperation::Update => update(pipe, collection, key, &payload),
        DatabaseOperation::UpdateOrderActivation => {
            check_slice_not_empty(&payload, stringify!(payload))?;
            let activations = full_redis_key(trader_key, ORDER_ACTIVATIONS);
            insert_hset(pipe, &activations, key.as_bytes(), payload[0].as_ref());
            Ok(())
        }
        DatabaseOperation::ReplaceList => {
            replace_list_operation(pipe, trader_key, collection, key, &payload)
        }
        DatabaseOperation::WritePosition {
            position_id,
            replace_fills,
        } => write_position(
            pipe,
            trader_key,
            key,
            *position_id,
            *replace_fills,
            &payload,
        ),
        _ => unreachable!("only pipeline operations are appended"),
    }
}

fn write_position(
    pipe: &mut Pipeline,
    trader_key: &str,
    key: &str,
    position_id: PositionId,
    replace_fills: bool,
    payload: &[Bytes],
) -> anyhow::Result<()> {
    let (fill, snapshot) = match (replace_fills, payload) {
        (true, [fill]) => (Some(fill), None),
        (true, [fill, snapshot]) => (Some(fill), Some(snapshot)),
        (false, [snapshot, ..]) => (None, Some(snapshot)),
        _ => anyhow::bail!("Invalid position write payload"),
    };

    if let Some(fill) = fill {
        replace_list(pipe, key, fill.as_ref());
    }

    if let Some(snapshot) = snapshot {
        let snapshot_key =
            format!("{trader_key}{REDIS_DELIMITER}{POSITION_SNAPSHOTS_PREFIX}{position_id}");
        insert_list(pipe, &snapshot_key, snapshot);
    }

    let source_key = full_redis_key(trader_key, INDEX_POSITIONS_REPLAY_SOURCE);
    pipe.hset(source_key, position_id.to_string(), snapshot.is_some());

    Ok(())
}

async fn execute_state_command(
    writer: &mut CacheWriter,
    trader_key: &str,
    encoding: SerializationEncoding,
    key: &str,
    operation: DatabaseOperation,
    payload: Option<Vec<Bytes>>,
) -> anyhow::Result<()> {
    let payload = payload.ok_or_else(|| anyhow::anyhow!("Null `payload` for {operation:?}"))?;

    match operation {
        DatabaseOperation::UpdateOrder => {
            log::debug!("Processing UPDATE_ORDER for key: {key}");
            update_order_event_log(writer, trader_key, encoding, key, &payload).await
        }
        DatabaseOperation::DeletePositionIndex => {
            let position_id = payload
                .first()
                .ok_or_else(|| anyhow::anyhow!("Empty position mapping payload"))?;
            delete_position_index(writer, key, position_id).await
        }
        _ => unreachable!("only stateful operations require a pipeline drain"),
    }
}

async fn flush_pending_pipeline(
    writer: &mut CacheWriter,
    pipe: &mut Pipeline,
    has_pending_ops: &mut bool,
) {
    if !*has_pending_ops {
        return;
    }

    if let Err(e) = writer.write_pipeline(pipe).await {
        writer.record_error(e);
    }

    *pipe = redis::pipe();
    pipe.atomic();
    *has_pending_ops = false;
}

async fn delete_position_index(
    writer: &mut CacheWriter,
    key: &str,
    position_id: &Bytes,
) -> anyhow::Result<()> {
    let mappings: Vec<(String, String)> = writer.con.hgetall(key).await?;
    writer.record_progress();

    let orders: Vec<_> = mappings
        .into_iter()
        .filter_map(|(order, position)| {
            (position.as_bytes() == position_id.as_ref()).then_some(order)
        })
        .collect();

    if !orders.is_empty() {
        writer.con.hdel::<_, _, ()>(key, orders).await?;
    }

    Ok(())
}

async fn update_order_event_log(
    writer: &mut CacheWriter,
    trader_key: &str,
    encoding: SerializationEncoding,
    key: &str,
    value: &[Bytes],
) -> anyhow::Result<()> {
    check_slice_not_empty(value, stringify!(value))?;

    let result: Vec<Bytes> = writer.con.lrange(key, 0, -1).await?;
    writer.record_progress();

    if result.is_empty() {
        log::warn!("Cannot update order in Redis, no existing state at {key}");
        return Ok(());
    }

    let mut append_pipe = redis::pipe();
    append_pipe.atomic();
    update_list(&mut append_pipe, key, value[0].as_ref());
    writer.write_pipeline(&append_pipe).await?;

    let mut payloads = result;
    payloads.push(value[0].clone());

    let order = DatabaseQueries::deserialize_order(encoding, &payloads).with_context(|| {
        format!("Order event append succeeded for {key}, but index replay failed rebuilding order")
    })?;

    let mut pipe = redis::pipe();
    pipe.atomic();
    update_order_indexes(&mut pipe, trader_key, &order);
    writer.write_pipeline(&pipe).await?;

    Ok(())
}

fn insert(pipe: &mut Pipeline, collection: &str, key: &str, value: &[Bytes]) -> anyhow::Result<()> {
    check_slice_not_empty(value, stringify!(value))?;

    match collection {
        INDEX => insert_index(pipe, key, value),
        GENERAL | CURRENCIES | INSTRUMENTS | INSTRUMENT_CLOSES | SYNTHETICS | ACTORS
        | STRATEGIES | HEALTH | CUSTOM => {
            insert_string(pipe, key, value[0].as_ref());
            Ok(())
        }
        ACCOUNTS | ORDERS | POSITIONS | SNAPSHOTS => {
            insert_list(pipe, key, value[0].as_ref());
            Ok(())
        }
        _ => anyhow::bail!("Unsupported operation: `insert` for collection '{collection}'"),
    }
}

/// Returns the transaction that stores a record with the currencies it references.
///
/// Redis discards a whole transaction when it refuses a queued command, such as a currency write the
/// writer has no access to, so this transaction holds no unrelated writes.
fn record_pipeline(
    trader_key: &str,
    encoding: SerializationEncoding,
    collection: &str,
    key: &str,
    operation: &DatabaseOperation,
    payload: Option<Vec<Bytes>>,
    currencies: &[Currency],
) -> anyhow::Result<Pipeline> {
    let mut pipe = redis::pipe();
    pipe.atomic();
    insert_missing_currencies(&mut pipe, trader_key, encoding, currencies)?;
    append_pipeline_command(&mut pipe, trader_key, collection, key, operation, payload)?;
    Ok(pipe)
}

/// Adds to a record's transaction the currencies it references that the database does not hold, so
/// a lost currency write cannot leave the record without them.
fn insert_missing_currencies(
    pipe: &mut Pipeline,
    trader_key: &str,
    encoding: SerializationEncoding,
    currencies: &[Currency],
) -> anyhow::Result<()> {
    for currency in currencies {
        // A token's record is stored only once its contract is checked, see `write_defi`
        #[cfg(feature = "defi")]
        if currency.code.contains('@') {
            continue;
        }

        let key = format!("{trader_key}{REDIS_DELIMITER}{CURRENCIES}{REDIS_DELIMITER}{currency}");
        let record = DatabaseQueries::serialize_payload(encoding, &CurrencyRecord::from(currency))?;
        pipe.set_options(
            key,
            record,
            SetOptions::default().conditional_set(ExistenceCheck::NX),
        );
    }

    Ok(())
}

fn insert_index(pipe: &mut Pipeline, key: &str, value: &[Bytes]) -> anyhow::Result<()> {
    let index_key = get_index_key(key)?;
    match index_key {
        INDEX_ORDER_IDS
        | INDEX_ORDERS
        | INDEX_ORDERS_OPEN
        | INDEX_ORDERS_CLOSED
        | INDEX_ORDERS_EMULATED
        | INDEX_ORDERS_INFLIGHT
        | INDEX_POSITIONS
        | INDEX_POSITIONS_OPEN
        | INDEX_POSITIONS_CLOSED => {
            insert_set(pipe, key, value[0].as_ref());
            Ok(())
        }
        INDEX_ORDER_POSITION => {
            insert_hset(pipe, key, value[0].as_ref(), value[1].as_ref());
            Ok(())
        }
        INDEX_ORDER_CLIENT => {
            if !value.len().is_multiple_of(2) {
                anyhow::bail!(
                    "Invalid hash index payload for '{index_key}': expected field-value pairs"
                );
            }

            let entries = value
                .as_chunks::<2>()
                .0
                .iter()
                .map(|entry| (entry[0].as_ref(), entry[1].as_ref()))
                .collect::<Vec<(&[u8], &[u8])>>();
            pipe.hset_multiple(key, &entries);
            Ok(())
        }
        _ => anyhow::bail!("Index unknown '{index_key}' on insert"),
    }
}

fn insert_string(pipe: &mut Pipeline, key: &str, value: &[u8]) {
    pipe.set(key, value);
}

fn insert_set(pipe: &mut Pipeline, key: &str, value: &[u8]) {
    pipe.sadd(key, value);
}

fn insert_hset(pipe: &mut Pipeline, key: &str, name: &[u8], value: &[u8]) {
    pipe.hset(key, name, value);
}

fn insert_list(pipe: &mut Pipeline, key: &str, value: &[u8]) {
    pipe.rpush(key, value);
}

fn replace_list(pipe: &mut Pipeline, key: &str, value: impl redis::ToRedisArgs) {
    pipe.del(key);
    pipe.rpush(key, value);
}

fn replace_list_operation(
    pipe: &mut Pipeline,
    trader_key: &str,
    collection: &str,
    key: &str,
    value: &[Bytes],
) -> anyhow::Result<()> {
    check_slice_not_empty(value, stringify!(value))?;

    match collection {
        ACCOUNTS | ORDERS | POSITIONS => {
            replace_list(pipe, key, value[0].as_ref());
            if collection == ORDERS {
                delete_order_activation(pipe, trader_key, key);
            }

            Ok(())
        }
        _ => anyhow::bail!("Unsupported operation: `replace_list` for collection '{collection}'"),
    }
}

fn update(pipe: &mut Pipeline, collection: &str, key: &str, value: &[Bytes]) -> anyhow::Result<()> {
    check_slice_not_empty(value, stringify!(value))?;

    match collection {
        ACCOUNTS | ORDERS | POSITIONS => {
            update_list(pipe, key, value[0].as_ref());
            Ok(())
        }
        _ => anyhow::bail!("Unsupported operation: `update` for collection '{collection}'"),
    }
}

fn update_list(pipe: &mut Pipeline, key: &str, value: &[u8]) {
    pipe.rpush_exists(key, value);
}

fn delete(
    pipe: &mut Pipeline,
    trader_key: &str,
    collection: &str,
    key: &str,
    value: Option<Vec<Bytes>>,
) -> anyhow::Result<()> {
    log::debug!(
        "delete: collection={}, key={}, has_payload={}",
        collection,
        key,
        value.is_some()
    );

    match collection {
        INDEX => delete_from_index(pipe, key, value),
        ORDERS | POSITIONS | ACCOUNTS | ACTORS | STRATEGIES | SNAPSHOTS | GENERAL => {
            delete_string(pipe, key);
            if collection == ORDERS {
                delete_order_activation(pipe, trader_key, key);
            }

            Ok(())
        }
        _ => anyhow::bail!("Unsupported operation: `delete` for collection '{collection}'"),
    }
}

fn delete_from_index(
    pipe: &mut Pipeline,
    key: &str,
    value: Option<Vec<Bytes>>,
) -> anyhow::Result<()> {
    let value = value.ok_or_else(|| anyhow::anyhow!("Empty `payload` for `delete` '{key}'"))?;
    let index_key = get_index_key(key)?;

    match index_key {
        INDEX_ORDER_IDS
        | INDEX_ORDERS
        | INDEX_ORDERS_OPEN
        | INDEX_ORDERS_CLOSED
        | INDEX_ORDERS_EMULATED
        | INDEX_ORDERS_INFLIGHT
        | INDEX_POSITIONS
        | INDEX_POSITIONS_OPEN
        | INDEX_POSITIONS_CLOSED => {
            remove_from_set(pipe, key, value[0].as_ref());
            Ok(())
        }
        INDEX_ORDER_POSITION | INDEX_ORDER_CLIENT | INDEX_POSITIONS_REPLAY_SOURCE => {
            remove_from_hash(pipe, key, value[0].as_ref());
            Ok(())
        }
        _ => anyhow::bail!("Unsupported index operation: remove from '{index_key}'"),
    }
}

fn remove_from_set(pipe: &mut Pipeline, key: &str, member: &[u8]) {
    pipe.srem(key, member);
}

fn remove_from_hash(pipe: &mut Pipeline, key: &str, field: &[u8]) {
    pipe.hdel(key, field);
}

fn delete_string(pipe: &mut Pipeline, key: &str) {
    pipe.del(key);
}

fn instrument_currencies(instrument: &InstrumentAny) -> Vec<Currency> {
    distinct_currencies(
        [
            instrument.base_currency(),
            instrument.strike_currency(),
            Some(instrument.quote_currency()),
            Some(instrument.settlement_currency()),
        ]
        .into_iter()
        .flatten(),
    )
}

fn distinct_currencies(currencies: impl Iterator<Item = Currency>) -> Vec<Currency> {
    let mut seen = AHashSet::new();
    currencies
        .filter(|currency| seen.insert(*currency))
        .collect()
}

fn full_redis_key(trader_key: &str, key: &str) -> String {
    format!("{trader_key}{REDIS_DELIMITER}{key}")
}

fn delete_order_activation(pipe: &mut Pipeline, trader_key: &str, order_key: &str) {
    let activations = full_redis_key(trader_key, ORDER_ACTIVATIONS);
    remove_from_hash(pipe, &activations, order_key.as_bytes());
}

fn update_order_indexes(pipe: &mut Pipeline, trader_key: &str, order: &OrderAny) {
    let client_order_id = order.client_order_id();
    let order_id_bytes = client_order_id.to_string();

    insert_set(
        pipe,
        &full_redis_key(trader_key, INDEX_ORDERS),
        order_id_bytes.as_bytes(),
    );

    if order.venue_order_id().is_some() {
        insert_set(
            pipe,
            &full_redis_key(trader_key, INDEX_ORDER_IDS),
            order_id_bytes.as_bytes(),
        );
    }

    if order.is_inflight() {
        insert_set(
            pipe,
            &full_redis_key(trader_key, INDEX_ORDERS_INFLIGHT),
            order_id_bytes.as_bytes(),
        );
    } else {
        remove_from_set(
            pipe,
            &full_redis_key(trader_key, INDEX_ORDERS_INFLIGHT),
            order_id_bytes.as_bytes(),
        );
    }

    if order.is_open() {
        remove_from_set(
            pipe,
            &full_redis_key(trader_key, INDEX_ORDERS_CLOSED),
            order_id_bytes.as_bytes(),
        );
        insert_set(
            pipe,
            &full_redis_key(trader_key, INDEX_ORDERS_OPEN),
            order_id_bytes.as_bytes(),
        );
    } else if order.is_closed() {
        remove_from_set(
            pipe,
            &full_redis_key(trader_key, INDEX_ORDERS_OPEN),
            order_id_bytes.as_bytes(),
        );
        insert_set(
            pipe,
            &full_redis_key(trader_key, INDEX_ORDERS_CLOSED),
            order_id_bytes.as_bytes(),
        );
    }

    if order.emulation_trigger().is_some() && !order.is_closed() {
        insert_set(
            pipe,
            &full_redis_key(trader_key, INDEX_ORDERS_EMULATED),
            order_id_bytes.as_bytes(),
        );
    } else {
        remove_from_set(
            pipe,
            &full_redis_key(trader_key, INDEX_ORDERS_EMULATED),
            order_id_bytes.as_bytes(),
        );
    }
}

fn format_timestamp(timestamp: UnixNanos) -> String {
    format!("{:.9}", timestamp.to_datetime_utc())
}

fn get_trader_key(trader_id: TraderId, instance_id: UUID4, config: &CacheConfig) -> String {
    let mut key = String::new();

    if config.use_trader_prefix {
        key.push_str("trader-");
    }

    key.push_str(trader_id.as_str());

    if config.use_instance_id {
        key.push(REDIS_DELIMITER);
        write!(key, "{instance_id}").expect("writing to String cannot fail");
    }

    key
}

fn split_collection_key(key: &str) -> anyhow::Result<(&str, &str)> {
    key.split_once(REDIS_DELIMITER).ok_or_else(|| {
        anyhow::anyhow!("Invalid `key`, missing a '{REDIS_DELIMITER}' delimiter, was {key}")
    })
}

#[derive(Debug)]
pub struct RedisCacheDatabaseAdapter {
    pub database: RedisCacheDatabase,
}

impl RedisCacheDatabaseAdapter {
    #[cfg(feature = "defi")]
    fn write_token_instrument(
        &self,
        instrument: &InstrumentAny,
        migration: Option<InstrumentMigration>,
    ) -> anyhow::Result<()> {
        use nautilus_model::defi::currency;
        let codes = currency::instrument_codes(instrument).map_err(crate::defi::integrity_error)?;
        let mut payloads = Vec::with_capacity(codes.len() + 1);
        for code in &codes {
            let (currency, _) = currency::lookup(Ustr::from(code)).ok_or_else(|| {
                crate::defi::integrity_error(format!("Missing token definition for {code}"))
            })?;

            let record = CurrencyRecord::from(&currency);
            payloads.push(Bytes::from(self.database.serialize_payload(&record)?));
        }

        let payload = if codes.is_empty() {
            self.database.serialize_payload(instrument)?
        } else {
            let record = crate::defi::InstrumentRecord {
                defi_currency_codes: codes.clone(),
                instrument: serde_json::to_value(instrument)?,
            };

            self.database.serialize_payload(&record)?
        };

        payloads.push(Bytes::from(payload));
        self.database.write_defi(
            format!("instruments:{}", instrument.id()),
            codes,
            payloads,
            instrument_currencies(instrument),
            migration,
        )
    }

    fn encoding(&self) -> SerializationEncoding {
        self.database.get_encoding()
    }

    fn send_command(
        &self,
        op_type: DatabaseOperation,
        key: String,
        payload: Option<Vec<Bytes>>,
    ) -> anyhow::Result<()> {
        self.send(DatabaseCommand::new(op_type, key, payload))
    }

    /// Sends a record with the currencies it references.
    fn send_record(
        &self,
        op_type: DatabaseOperation,
        key: String,
        payload: Vec<u8>,
        currencies: Vec<Currency>,
    ) -> anyhow::Result<()> {
        let mut op = DatabaseCommand::new(op_type, key, Some(vec![Bytes::from(payload)]));
        op.currencies = currencies;
        self.send(op)
    }

    fn send(&self, op: DatabaseCommand) -> anyhow::Result<()> {
        self.database
            .tx
            .send(op)
            .map_err(|e| anyhow::anyhow!("{FAILED_TX_CHANNEL}: {e}"))
    }

    fn append_list(&self, key: String, payload: Bytes) -> anyhow::Result<()> {
        self.send_command(DatabaseOperation::Update, key, Some(vec![payload]))
    }

    fn write_account_event(
        &self,
        op_type: DatabaseOperation,
        account: &AccountAny,
    ) -> anyhow::Result<()> {
        let account_id = account.id();
        let event: AccountState = account.last_event().ok_or_else(|| {
            anyhow::anyhow!("Cannot persist account with no events: {account_id}")
        })?;

        let key = format!("{ACCOUNTS}{REDIS_DELIMITER}{account_id}");
        let payload = self.database.serialize_payload(&event)?;
        let currencies = distinct_currencies(event.currencies());
        self.send_record(op_type, key, payload, currencies)
    }

    fn serialize_order_event(&self, order_event: &OrderEventAny) -> anyhow::Result<Bytes> {
        let payload = self.database.serialize_payload(order_event)?;
        Ok(Bytes::from(payload))
    }

    fn serialize_position_event(&self, position: &Position) -> anyhow::Result<Bytes> {
        let event: OrderFilled = position.last_event().ok_or_else(|| {
            anyhow::anyhow!("Cannot persist position with no events: {}", position.id)
        })?;

        let payload = self.database.serialize_payload(&event)?;
        Ok(Bytes::from(payload))
    }

    fn load_state(&self, key: String) -> anyhow::Result<AHashMap<String, Bytes>> {
        let mut con = self.database.con.clone();
        let trader_key = self.database.trader_key.clone();
        let encoding = self.encoding();
        let (tx, rx) = mpsc::channel();

        get_runtime().spawn(async move {
            let result = async {
                let full_key = format!("{trader_key}{REDIS_DELIMITER}{key}");
                let value: Option<Bytes> = con.get(&full_key).await?;
                let Some(value) = value else {
                    return Ok(AHashMap::new());
                };

                Self::deserialize_state(encoding, &value)
            }
            .await;

            if let Err(e) = tx.send(result) {
                log::error!("Failed to send state load result for '{key}': {e:?}");
            }
        });

        blocking_recv(&rx).map_err(|e| anyhow::anyhow!("load_state channel closed: {e}"))?
    }

    fn deserialize_state(
        encoding: SerializationEncoding,
        value: &[u8],
    ) -> anyhow::Result<AHashMap<String, Bytes>> {
        match encoding {
            SerializationEncoding::MsgPack => Ok(rmp_serde::from_slice(value)?),
            SerializationEncoding::Json => {
                let values: AHashMap<String, serde_json::Value> = serde_json::from_slice(value)?;
                values
                    .into_iter()
                    .map(|(key, value)| {
                        let bytes = match value {
                            serde_json::Value::String(value) => {
                                Bytes::from(BASE64_STANDARD.decode(value)?)
                            }
                            value => serde_json::from_value(value)?,
                        };

                        Ok((key, bytes))
                    })
                    .collect()
            }
            SerializationEncoding::Sbe => {
                anyhow::bail!("SBE encoding is not supported for Redis cache payloads")
            }
        }
    }

    fn update_state(&self, key: String, state: &AHashMap<String, Bytes>) -> anyhow::Result<()> {
        let payload = self.database.serialize_payload(state)?;
        self.database.insert(key, Some(vec![Bytes::from(payload)]))
    }

    fn replace_list(&self, key: String, payload: Bytes) -> anyhow::Result<()> {
        self.send_command(DatabaseOperation::ReplaceList, key, Some(vec![payload]))
    }
}

#[async_trait::async_trait]
impl CacheDatabaseFactory for RedisCacheConfig {
    async fn create(
        &self,
        trader_id: TraderId,
        instance_id: UUID4,
        config: CacheConfig,
    ) -> anyhow::Result<Box<dyn CacheDatabaseAdapter>> {
        let database =
            RedisCacheDatabase::new(trader_id, instance_id, config, self.clone()).await?;
        Ok(Box::new(RedisCacheDatabaseAdapter { database }))
    }
}

#[async_trait::async_trait]
impl CacheDatabaseAdapter for RedisCacheDatabaseAdapter {
    fn close(&mut self) -> anyhow::Result<()> {
        self.database.close_writer()
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        self.database.flushdb_sync()
    }

    async fn load_all(&self) -> anyhow::Result<CacheMap> {
        log::debug!("Loading all data");

        DatabaseQueries::load_all_batched(
            &self.database.con,
            self.encoding(),
            &self.database.trader_key,
            self.database.bulk_read_batch_size.unwrap_or(usize::MAX),
        )
        .await
    }

    fn load(&self) -> anyhow::Result<AHashMap<String, Bytes>> {
        let con = self.database.con.clone();
        let trader_key = self.database.trader_key.clone();
        let batch_size = self.database.bulk_read_batch_size.unwrap_or(usize::MAX);
        let (tx, rx) = mpsc::channel();

        get_runtime().spawn(async move {
            let result = async {
                let pattern = format!("{trader_key}{REDIS_DELIMITER}{GENERAL}:*");
                let mut con_scan = con.clone();
                let keys = DatabaseQueries::scan_keys(&mut con_scan, pattern).await?;
                if keys.is_empty() {
                    return Ok(AHashMap::new());
                }

                let values = DatabaseQueries::read_bulk_batched(&con, &keys, batch_size).await?;
                let prefix = format!("{trader_key}{REDIS_DELIMITER}{GENERAL}{REDIS_DELIMITER}");
                let mut general = AHashMap::new();

                for (key, value) in keys.into_iter().zip(values) {
                    let Some(value) = value else {
                        continue;
                    };

                    if let Some(clean_key) = key.strip_prefix(&prefix) {
                        general.insert(clean_key.to_string(), value);
                    }
                }

                Ok(general)
            }
            .await;

            if let Err(e) = tx.send(result) {
                log::error!("Failed to send general load result: {e:?}");
            }
        });

        blocking_recv(&rx).map_err(|e| anyhow::anyhow!("load channel closed: {e}"))?
    }

    async fn load_currencies(&self) -> anyhow::Result<AHashMap<Ustr, Currency>> {
        DatabaseQueries::load_currencies_batched(
            &self.database.con,
            &self.database.trader_key,
            self.encoding(),
            self.database.bulk_read_batch_size.unwrap_or(usize::MAX),
        )
        .await
    }

    async fn load_instruments(&self) -> anyhow::Result<AHashMap<InstrumentId, InstrumentAny>> {
        DatabaseQueries::load_instruments(
            &self.database.con,
            &self.database.trader_key,
            self.encoding(),
        )
        .await
    }

    async fn load_instrument_closes(
        &self,
    ) -> anyhow::Result<AHashMap<InstrumentId, InstrumentClose>> {
        DatabaseQueries::load_instrument_closes_batched(
            &self.database.con,
            &self.database.trader_key,
            self.encoding(),
            self.database.bulk_read_batch_size.unwrap_or(usize::MAX),
        )
        .await
    }

    async fn load_synthetics(&self) -> anyhow::Result<AHashMap<InstrumentId, SyntheticInstrument>> {
        DatabaseQueries::load_synthetics(
            &self.database.con,
            &self.database.trader_key,
            self.encoding(),
        )
        .await
    }

    async fn load_accounts(&self) -> anyhow::Result<AHashMap<AccountId, AccountAny>> {
        DatabaseQueries::load_accounts(
            &self.database.con,
            &self.database.trader_key,
            self.encoding(),
        )
        .await
    }

    async fn load_orders(&self) -> anyhow::Result<AHashMap<ClientOrderId, OrderAny>> {
        DatabaseQueries::load_orders(
            &self.database.con,
            &self.database.trader_key,
            self.encoding(),
        )
        .await
    }

    async fn load_positions(&self) -> anyhow::Result<AHashMap<PositionId, Position>> {
        DatabaseQueries::load_positions(
            &self.database.con,
            &self.database.trader_key,
            self.encoding(),
        )
        .await
    }

    fn load_index_order_position(&self) -> anyhow::Result<AHashMap<ClientOrderId, PositionId>> {
        let con = self.database.con.clone();
        let trader_key = self.database.trader_key.clone();
        let (tx, rx) = mpsc::channel();

        get_runtime().spawn(async move {
            let result = DatabaseQueries::load_index_order_position(&con, &trader_key).await;
            if let Err(e) = tx.send(result) {
                log::error!("Failed to send load_index_order_position result: {e:?}");
            }
        });

        blocking_recv(&rx)
            .map_err(|e| anyhow::anyhow!("load_index_order_position channel closed: {e}"))?
    }

    fn load_index_order_client(&self) -> anyhow::Result<AHashMap<ClientOrderId, ClientId>> {
        let con = self.database.con.clone();
        let trader_key = self.database.trader_key.clone();
        let (tx, rx) = mpsc::channel();

        get_runtime().spawn(async move {
            let result = DatabaseQueries::load_index_order_client(&con, &trader_key).await;
            if let Err(e) = tx.send(result) {
                log::error!("Failed to send load_index_order_client result: {e:?}");
            }
        });

        blocking_recv(&rx)
            .map_err(|e| anyhow::anyhow!("load_index_order_client channel closed: {e}"))?
    }

    async fn load_currency(&self, code: &Ustr) -> anyhow::Result<Option<Currency>> {
        DatabaseQueries::load_currency(
            &self.database.con,
            &self.database.trader_key,
            code,
            self.encoding(),
        )
        .await
    }

    async fn load_instrument(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<InstrumentAny>> {
        load_instrument(
            &self.database.con,
            &self.database.trader_key,
            instrument_id,
            self.encoding(),
            self.database.bulk_read_batch_size.unwrap_or(usize::MAX),
        )
        .await
    }

    async fn load_synthetic(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<SyntheticInstrument>> {
        DatabaseQueries::load_synthetic(
            &self.database.con,
            &self.database.trader_key,
            instrument_id,
            self.encoding(),
        )
        .await
    }

    fn load_instrument_sync(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<InstrumentAny>> {
        let con = self.database.con.clone();
        let trader_key = self.database.trader_key.clone();
        let encoding = self.encoding();
        let instrument_id = *instrument_id;
        let batch_size = self.database.bulk_read_batch_size.unwrap_or(usize::MAX);
        block_on_nautilus_with(move || async move {
            load_instrument(&con, &trader_key, &instrument_id, encoding, batch_size).await
        })
    }

    fn load_synthetic_sync(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<SyntheticInstrument>> {
        let con = self.database.con.clone();
        let trader_key = self.database.trader_key.clone();
        let encoding = self.encoding();
        let instrument_id = *instrument_id;
        block_on_nautilus_with(move || async move {
            DatabaseQueries::load_synthetic(&con, &trader_key, &instrument_id, encoding).await
        })
    }

    async fn load_account(&self, account_id: &AccountId) -> anyhow::Result<Option<AccountAny>> {
        DatabaseQueries::load_account(
            &self.database.con,
            &self.database.trader_key,
            account_id,
            self.encoding(),
        )
        .await
    }

    async fn load_order(
        &self,
        client_order_id: &ClientOrderId,
    ) -> anyhow::Result<Option<OrderAny>> {
        DatabaseQueries::load_order(
            &self.database.con,
            &self.database.trader_key,
            client_order_id,
            self.encoding(),
        )
        .await
    }

    async fn load_position(&self, position_id: &PositionId) -> anyhow::Result<Option<Position>> {
        DatabaseQueries::load_position(
            &self.database.con,
            &self.database.trader_key,
            position_id,
            self.encoding(),
        )
        .await
    }

    fn load_actor(&self, actor_id: &ActorId) -> anyhow::Result<AHashMap<String, Bytes>> {
        let key = format!("{ACTORS}{REDIS_DELIMITER}{actor_id}{REDIS_DELIMITER}state");
        self.load_state(key)
    }

    fn load_strategy(&self, strategy_id: &StrategyId) -> anyhow::Result<AHashMap<String, Bytes>> {
        let key = format!("{STRATEGIES}{REDIS_DELIMITER}{strategy_id}{REDIS_DELIMITER}state");
        self.load_state(key)
    }

    fn load_signals(&self, _name: &str) -> anyhow::Result<Vec<Signal>> {
        anyhow::bail!("Loading signals from Redis cache adapter not supported")
    }

    fn load_custom_data(&self, data_type: &DataType) -> anyhow::Result<Vec<CustomData>> {
        self.database.load_custom_data(data_type)
    }

    fn load_order_snapshot(
        &self,
        _client_order_id: &ClientOrderId,
    ) -> anyhow::Result<Option<OrderSnapshot>> {
        anyhow::bail!("Loading order snapshots from Redis cache adapter not supported")
    }

    fn load_position_snapshot(
        &self,
        _position_id: &PositionId,
    ) -> anyhow::Result<Option<PositionSnapshot>> {
        anyhow::bail!("Loading position snapshots from Redis cache adapter not supported")
    }

    fn load_quotes(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<QuoteTick>> {
        anyhow::bail!("Loading quote data for Redis cache adapter not supported")
    }

    fn load_trades(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<TradeTick>> {
        anyhow::bail!("Loading market data for Redis cache adapter not supported")
    }

    fn load_funding_rates(
        &self,
        _instrument_id: &InstrumentId,
    ) -> anyhow::Result<Vec<FundingRateUpdate>> {
        anyhow::bail!("Loading market data for Redis cache adapter not supported")
    }

    fn load_bars(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<Bar>> {
        anyhow::bail!("Loading market data for Redis cache adapter not supported")
    }

    fn add(&self, key: String, value: Bytes) -> anyhow::Result<()> {
        let key = format!("{GENERAL}{REDIS_DELIMITER}{key}");
        self.database.insert(key, Some(vec![value]))
    }

    fn add_currency(&self, currency: &Currency) -> anyhow::Result<()> {
        #[cfg(feature = "defi")]
        if nautilus_model::defi::currency::check(*currency)
            .map_err(crate::defi::integrity_error)?
            .is_some()
            || currency.code.contains('@')
        {
            let record = CurrencyRecord::from(currency);
            let payload = self.database.serialize_payload(&record)?;
            return self.database.write_defi(
                format!("currencies:{}", currency.code),
                vec![currency.code.to_string()],
                vec![Bytes::from(payload)],
                Vec::new(),
                None,
            );
        }

        let key = format!("{CURRENCIES}{REDIS_DELIMITER}{}", currency.code);
        let record = CurrencyRecord::from(currency);
        let payload = self.database.serialize_payload(&record)?;
        self.database.insert(key, Some(vec![Bytes::from(payload)]))
    }

    fn add_instrument(&self, instrument: &InstrumentAny) -> anyhow::Result<()> {
        #[cfg(feature = "defi")]
        {
            self.write_token_instrument(instrument, None)
        }

        #[cfg(not(feature = "defi"))]
        {
            let key = format!("{INSTRUMENTS}{REDIS_DELIMITER}{}", instrument.id());
            let payload = self.database.serialize_payload(instrument)?;
            let currencies = instrument_currencies(instrument);
            self.send_record(DatabaseOperation::Insert, key, payload, currencies)
        }
    }

    #[cfg(feature = "defi")]
    fn add_defi_instrument(
        &self,
        instrument: &InstrumentAny,
        migration: InstrumentMigration,
    ) -> anyhow::Result<()> {
        self.write_token_instrument(instrument, Some(migration))
    }

    fn add_instrument_close(&self, close: &InstrumentClose) -> anyhow::Result<()> {
        let key = format!(
            "{INSTRUMENT_CLOSES}{REDIS_DELIMITER}{}",
            close.instrument_id
        );
        let payload = self.database.serialize_payload(close)?;
        self.database.insert(key, Some(vec![Bytes::from(payload)]))
    }

    fn add_synthetic(&self, synthetic: &SyntheticInstrument) -> anyhow::Result<()> {
        let key = format!("{SYNTHETICS}{REDIS_DELIMITER}{}", synthetic.id);
        let payload = self.database.serialize_payload(synthetic)?;
        self.database.insert(key, Some(vec![Bytes::from(payload)]))
    }

    fn add_account(&self, account: &AccountAny) -> anyhow::Result<()> {
        self.write_account_event(DatabaseOperation::Insert, account)
    }

    fn add_order(&self, order: &OrderAny, client_id: Option<ClientId>) -> anyhow::Result<()> {
        let client_order_id = order.client_order_id();
        let key = format!("{ORDERS}{REDIS_DELIMITER}{client_order_id}");

        let event = OrderEventAny::Initialized(order.init_event().clone());
        let payload = self.serialize_order_event(&event)?;
        self.replace_list(key, payload)?;

        let order_id_bytes = Bytes::from(client_order_id.to_string());
        self.database
            .insert(INDEX_ORDERS.to_string(), Some(vec![order_id_bytes.clone()]))?;

        if order.emulation_trigger().is_some() {
            self.database.insert(
                INDEX_ORDERS_EMULATED.to_string(),
                Some(vec![order_id_bytes.clone()]),
            )?;
        }

        if let Some(client_id) = client_id {
            self.database.insert(
                INDEX_ORDER_CLIENT.to_string(),
                Some(vec![order_id_bytes, Bytes::from(client_id.to_string())]),
            )?;
        }

        Ok(())
    }

    fn add_order_snapshot(&self, snapshot: &OrderSnapshot) -> anyhow::Result<()> {
        let key = format!(
            "{SNAPSHOTS}{REDIS_DELIMITER}{ORDERS}{REDIS_DELIMITER}{}",
            snapshot.client_order_id
        );
        let payload = self.database.serialize_payload(snapshot)?;
        self.database.insert(key, Some(vec![Bytes::from(payload)]))
    }

    fn add_position(&self, position: &Position) -> anyhow::Result<()> {
        let position_id = position.id;
        let key = format!("{POSITIONS}{REDIS_DELIMITER}{position_id}");

        let fill = self.serialize_position_event(position)?;
        let mut payload = vec![fill];

        if position.requires_replay_state() {
            let snapshot = PositionSnapshot::from_replay_state(position, None);
            let snapshot_payload = self.database.serialize_payload(&snapshot)?;
            payload.push(Bytes::from(snapshot_payload));
        }

        self.send_command(
            DatabaseOperation::WritePosition {
                position_id,
                replace_fills: true,
            },
            key,
            Some(payload),
        )?;

        let position_id_bytes = Bytes::from(position_id.to_string());
        self.database.insert(
            INDEX_POSITIONS.to_string(),
            Some(vec![position_id_bytes.clone()]),
        )?;
        self.database.insert(
            INDEX_POSITIONS_OPEN.to_string(),
            Some(vec![position_id_bytes.clone()]),
        )?;
        self.send_command(
            DatabaseOperation::Delete,
            INDEX_POSITIONS_CLOSED.to_string(),
            Some(vec![position_id_bytes]),
        )?;

        Ok(())
    }

    fn add_position_snapshot(&self, snapshot: &PositionSnapshot) -> anyhow::Result<()> {
        let position_id = snapshot.position_id;
        let key = format!("{POSITION_SNAPSHOTS_PREFIX}{position_id}");
        let payload = self.database.serialize_payload(snapshot)?;
        let payload = Some(vec![Bytes::from(payload)]);

        if snapshot.replay_state.is_some() {
            self.send_command(
                DatabaseOperation::WritePosition {
                    position_id,
                    replace_fills: false,
                },
                key,
                payload,
            )
        } else {
            self.send_command(DatabaseOperation::Insert, key, payload)
        }
    }

    fn add_order_book(&self, _order_book: &OrderBook) -> anyhow::Result<()> {
        anyhow::bail!("Saving market data for Redis cache adapter not supported")
    }

    fn add_signal(&self, _signal: &Signal) -> anyhow::Result<()> {
        anyhow::bail!("Saving signals for Redis cache adapter not supported")
    }

    fn add_custom_data(&self, data: &CustomData) -> anyhow::Result<()> {
        self.database.add_custom_data(data)
    }

    fn add_quote(&self, _quote: &QuoteTick) -> anyhow::Result<()> {
        anyhow::bail!("Saving market data for Redis cache adapter not supported")
    }

    fn add_trade(&self, _trade: &TradeTick) -> anyhow::Result<()> {
        anyhow::bail!("Saving market data for Redis cache adapter not supported")
    }

    fn add_funding_rate(&self, _funding_rate: &FundingRateUpdate) -> anyhow::Result<()> {
        anyhow::bail!("Saving market data for Redis cache adapter not supported")
    }

    fn add_bar(&self, _bar: &Bar) -> anyhow::Result<()> {
        anyhow::bail!("Saving market data for Redis cache adapter not supported")
    }

    fn delete_actor(&self, actor_id: &ActorId) -> anyhow::Result<()> {
        let key = format!("{ACTORS}{REDIS_DELIMITER}{actor_id}{REDIS_DELIMITER}state");
        let op = DatabaseCommand::new(DatabaseOperation::Delete, key, None);
        self.database
            .tx
            .send(op)
            .map_err(|e| anyhow::anyhow!("{FAILED_TX_CHANNEL}: {e}"))
    }

    fn delete_strategy(&self, component_id: &StrategyId) -> anyhow::Result<()> {
        let key = format!("{STRATEGIES}{REDIS_DELIMITER}{component_id}{REDIS_DELIMITER}state");
        let op = DatabaseCommand::new(DatabaseOperation::Delete, key, None);
        self.database
            .tx
            .send(op)
            .map_err(|e| anyhow::anyhow!("{FAILED_TX_CHANNEL}: {e}"))
    }

    fn delete_order(&self, client_order_id: &ClientOrderId) -> anyhow::Result<()> {
        self.database.delete_order(client_order_id)
    }

    fn delete_position(&self, position_id: &PositionId) -> anyhow::Result<()> {
        self.database.delete_position(position_id)
    }

    fn delete_account_event(&self, account_id: &AccountId, event_id: &str) -> anyhow::Result<()> {
        self.database.delete_account_event(account_id, event_id)
    }

    fn purge_account_events(
        &self,
        account_id: &AccountId,
        _removed_event_ids: &[UUID4],
        ts_now: UnixNanos,
        lookback_secs: u64,
    ) -> anyhow::Result<()> {
        self.database.account_event_command(
            *account_id,
            DatabaseOperation::PurgeAccountEvents {
                ts_now,
                lookback_secs,
            },
        )
    }

    fn index_venue_order_id(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> anyhow::Result<()> {
        self.database.insert(
            INDEX_ORDER_IDS.to_string(),
            Some(vec![Bytes::from(client_order_id.to_string())]),
        )?;
        log::debug!("Indexed {client_order_id:?} -> {venue_order_id:?}");
        Ok(())
    }

    fn index_order_position(
        &self,
        client_order_id: ClientOrderId,
        position_id: PositionId,
    ) -> anyhow::Result<()> {
        self.database.insert(
            INDEX_ORDER_POSITION.to_string(),
            Some(vec![
                Bytes::from(client_order_id.to_string()),
                Bytes::from(position_id.to_string()),
            ]),
        )
    }

    fn index_order_clients(&self, claims: &[(ClientOrderId, ClientId)]) -> anyhow::Result<()> {
        if claims.is_empty() {
            return Ok(());
        }

        let mut payload = Vec::with_capacity(claims.len() * 2);
        for (client_order_id, client_id) in claims {
            payload.push(Bytes::from(client_order_id.to_string()));
            payload.push(Bytes::from(client_id.to_string()));
        }

        self.database
            .insert(INDEX_ORDER_CLIENT.to_string(), Some(payload))
    }

    fn update_actor(
        &self,
        actor_id: &ActorId,
        state: &AHashMap<String, Bytes>,
    ) -> anyhow::Result<()> {
        let key = format!("{ACTORS}{REDIS_DELIMITER}{actor_id}{REDIS_DELIMITER}state");
        self.update_state(key, state)
    }

    fn update_strategy(
        &self,
        strategy_id: &StrategyId,
        state: &AHashMap<String, Bytes>,
    ) -> anyhow::Result<()> {
        let key = format!("{STRATEGIES}{REDIS_DELIMITER}{strategy_id}{REDIS_DELIMITER}state");
        self.update_state(key, state)
    }

    fn update_account(&self, account: &AccountAny) -> anyhow::Result<()> {
        self.write_account_event(DatabaseOperation::Update, account)
    }

    fn update_order(&self, order_event: &OrderEventAny) -> anyhow::Result<()> {
        let client_order_id = order_event.client_order_id();
        let key = format!("{ORDERS}{REDIS_DELIMITER}{client_order_id}");
        let payload = self.database.serialize_payload(order_event)?;

        let op = DatabaseCommand::new(
            DatabaseOperation::UpdateOrder,
            key,
            Some(vec![Bytes::from(payload)]),
        );
        self.database
            .tx
            .send(op)
            .map_err(|e| anyhow::anyhow!("{FAILED_TX_CHANNEL}: {e}"))
    }

    fn store_trailing_stop_activation(
        &self,
        client_order_id: ClientOrderId,
        init_id: UUID4,
        activation_price: Price,
    ) -> anyhow::Result<()> {
        let key = format!("{ORDERS}{REDIS_DELIMITER}{client_order_id}");

        let record = OrderActivationRecord {
            init_id,
            activation_price,
        };

        let payload = self.database.serialize_payload(&record)?;
        self.send_command(
            DatabaseOperation::UpdateOrderActivation,
            key,
            Some(vec![Bytes::from(payload)]),
        )
    }

    fn update_position(&self, position: &Position) -> anyhow::Result<()> {
        let position_id = position.id;
        if position.requires_replay_state() {
            self.add_position_snapshot(&PositionSnapshot::from_replay_state(position, None))?;
        } else {
            let key = format!("{POSITIONS}{REDIS_DELIMITER}{position_id}");
            let payload = self.serialize_position_event(position)?;
            self.append_list(key, payload)?;
        }

        let position_id_bytes = Bytes::from(position_id.to_string());

        if position.is_open() {
            self.database.insert(
                INDEX_POSITIONS_OPEN.to_string(),
                Some(vec![position_id_bytes.clone()]),
            )?;
            self.send_command(
                DatabaseOperation::Delete,
                INDEX_POSITIONS_CLOSED.to_string(),
                Some(vec![position_id_bytes]),
            )?;
        } else if position.is_closed() {
            self.database.insert(
                INDEX_POSITIONS_CLOSED.to_string(),
                Some(vec![position_id_bytes.clone()]),
            )?;
            self.send_command(
                DatabaseOperation::Delete,
                INDEX_POSITIONS_OPEN.to_string(),
                Some(vec![position_id_bytes]),
            )?;
        }

        Ok(())
    }

    fn snapshot_order_state(&self, order: &OrderAny) -> anyhow::Result<()> {
        let snapshot = OrderSnapshot::from(order.clone());
        self.add_order_snapshot(&snapshot)
    }

    fn snapshot_position_state(
        &self,
        position: &Position,
        ts_snapshot: UnixNanos,
        unrealized_pnl: Option<Money>,
    ) -> anyhow::Result<()> {
        let mut snapshot = PositionSnapshot::from(position, unrealized_pnl);
        snapshot.ts_init = ts_snapshot;
        self.add_position_snapshot(&snapshot)
    }

    fn heartbeat(&self, timestamp: UnixNanos) -> anyhow::Result<()> {
        let timestamp = format_timestamp(timestamp);
        self.database.insert(
            format!("{HEALTH}{REDIS_DELIMITER}heartbeat"),
            Some(vec![Bytes::from(timestamp)]),
        )
    }
}

async fn load_instrument(
    con: &ConnectionManager,
    trader_key: &str,
    instrument_id: &InstrumentId,
    encoding: SerializationEncoding,
    batch_size: usize,
) -> anyhow::Result<Option<InstrumentAny>> {
    register_persisted_currencies(con, trader_key, encoding, batch_size, || {}).await?;
    DatabaseQueries::load_instrument(con, trader_key, instrument_id, encoding).await
}

async fn register_persisted_currencies(
    con: &ConnectionManager,
    trader_key: &str,
    encoding: SerializationEncoding,
    batch_size: usize,
    on_reply: impl Fn() + Send + Sync,
) -> anyhow::Result<()> {
    let mut currencies = DatabaseQueries::load_currencies_batched_with_progress(
        con, trader_key, encoding, batch_size, on_reply,
    )
    .await?;
    register_loaded_currencies(&mut currencies)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[tokio::test]
    async fn test_wait_for_writer_cancels_the_stalled_task() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (mut pending_tx, pending_rx) = tokio::sync::oneshot::channel::<()>();

        let handle = tokio::spawn(async move {
            started_tx.send(()).unwrap();
            pending_rx.await?;
            Ok(())
        });

        started_rx.await.unwrap();
        let last_progress = Instant::now()
            .checked_sub(CACHE_WRITE_SHUTDOWN_TIMEOUT)
            .unwrap();
        let progress = Mutex::new(last_progress);

        let outcome = wait_for_writer(handle, &progress);

        assert!(matches!(outcome, Err(mpsc::RecvTimeoutError::Timeout)));
        tokio::time::timeout(Duration::from_secs(5), pending_tx.closed())
            .await
            .expect("Stalled writer retained its receiver");
    }

    #[rstest]
    fn test_get_trader_key_with_prefix_and_instance_id() {
        let trader_id = TraderId::from("tester-123");
        let instance_id = UUID4::new();
        let config = CacheConfig {
            use_instance_id: true,
            ..Default::default()
        };

        let key = get_trader_key(trader_id, instance_id, &config);
        assert!(key.starts_with("trader-tester-123:"));
        assert!(key.ends_with(&instance_id.to_string()));
    }

    #[rstest]
    fn test_split_collection_key_valid() {
        let key = "collection:123:456";
        assert_eq!(
            split_collection_key(key).unwrap(),
            ("collection", "123:456")
        );
    }

    #[rstest]
    fn test_split_collection_key_invalid() {
        let key = "no_delimiter";
        assert!(split_collection_key(key).is_err());
    }
}
