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

//! Provides Redis-backed cache database and message bus backing implementations.

pub mod cache;
pub mod msgbus;
pub mod queries;

mod stream_fields;

use std::{
    fmt::Write as _,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use nautilus_common::{logging::log_task_awaiting, msgbus::MessageBusConfig};
use nautilus_core::{UUID4, string::semver::SemVer};
use nautilus_model::identifiers::TraderId;
use redis::RedisError;

const REDIS_MIN_VERSION: &str = "6.2.0";
const REDIS_DELIMITER: char = ':';
const REDIS_INDEX_PATTERN: &str = ":index:";
const REDIS_XTRIM: &str = "XTRIM";
const REDIS_MINID: &str = "MINID";
const REDIS_FLUSHDB: &str = "FLUSHDB";

const ORDER_ACTIVATIONS: &str = "order_activations";

/// Extracts the index key from a full Redis key.
///
/// Handles keys with `instance_id` prefix by finding the `:index:` pattern.
/// For example, `trader-id:uuid:index:order_position` -> `index:order_position`.
pub(crate) fn get_index_key(key: &str) -> anyhow::Result<&str> {
    if let Some(pos) = key.find(REDIS_INDEX_PATTERN) {
        return Ok(&key[pos + 1..]);
    }

    if key.starts_with("index:") {
        return Ok(key);
    }

    anyhow::bail!("Invalid index key format: {key}")
}

async fn await_handle(
    handle: &mut Option<tokio::task::JoinHandle<()>>,
    task_name: &str,
    progress: Option<&Mutex<tokio::time::Instant>>,
) {
    let Some(task) = handle.as_mut() else {
        return;
    };

    log_task_awaiting(task_name);

    let timeout = Duration::from_secs(2);
    let start = tokio::time::Instant::now();
    let deadline = || {
        progress.map_or(start, |last_write| {
            *last_write.lock().unwrap_or_else(PoisonError::into_inner)
        }) + timeout
    };

    let mut expires_at = deadline();
    loop {
        if let Ok(result) = tokio::time::timeout_at(expires_at, &mut *task).await {
            if let Err(e) = result
                && !e.is_cancelled()
            {
                log::error!("Error awaiting task '{task_name}': {e:?}");
            }

            *handle = None;
            return;
        }

        let next = deadline();
        if next == expires_at {
            // Keep the handle so a later close can join after cancellation
            task.abort();
            log::warn!("Aborting task '{task_name}' after {timeout:?} shutdown timeout");
            return;
        }

        expires_at = next;
    }
}

/// Redis connection settings shared by Redis-owned config structs.
pub trait RedisConnectionConfig {
    fn host(&self) -> Option<&str>;
    fn port(&self) -> Option<u16>;
    fn username(&self) -> Option<&str>;
    fn password(&self) -> Option<&str>;
    fn ssl(&self) -> bool;
    fn connection_timeout(&self) -> u16;
    fn response_timeout(&self) -> u16;
    fn number_of_retries(&self) -> usize;
    fn exponent_base(&self) -> u64;
    fn max_delay(&self) -> u64;
    fn factor(&self) -> u64;
}

/// Validates the Redis connection credentials in `config`.
///
/// # Errors
///
/// Returns an error if a non-empty username is provided with a missing or empty password.
pub fn validate_redis_credentials(config: &impl RedisConnectionConfig) -> anyhow::Result<()> {
    let username = config.username().unwrap_or_default();
    let password = config.password().unwrap_or_default();
    if !username.is_empty() && password.is_empty() {
        anyhow::bail!(
            "Redis config error: username supplied without password. \
            Either supply a password or omit the username."
        );
    }

    Ok(())
}

/// Parses a Redis connection URL from the given Redis config, returning the
/// full URL and a redacted version with the password replaced by `***`.
///
/// Authentication matrix handled:
/// ┌───────────┬───────────┬────────────────────────────┐
/// │ Username  │ Password  │ Resulting user-info part   │
/// ├───────────┼───────────┼────────────────────────────┤
/// │ non-empty │ non-empty │ user:pass@                 │
/// │ empty     │ non-empty │ :pass@                     │
/// │ empty     │ empty     │ (omitted)                  │
/// └───────────┴───────────┴────────────────────────────┘
///
/// # Errors
///
/// Returns an error if a non-empty username is provided with a missing or empty password.
pub fn try_get_redis_url(config: &impl RedisConnectionConfig) -> anyhow::Result<(String, String)> {
    validate_redis_credentials(config)?;

    let host = config.host().unwrap_or("127.0.0.1");
    let port = config.port().unwrap_or(6379);
    let username = config.username().unwrap_or_default();
    let password = config.password().unwrap_or_default();
    let ssl = config.ssl();

    // Build the `userinfo@` portion for both the real and redacted URLs.
    let (auth, auth_redacted) = match (username.is_empty(), password.is_empty()) {
        // user:pass@
        (false, false) => (
            format!("{username}:{password}@"),
            format!("{username}:***@"),
        ),
        // :pass@
        (true, false) => (format!(":{password}@"), ":***@".to_string()),
        // no credentials (username-without-password already rejected above)
        (_, true) => (String::new(), String::new()),
    };

    let scheme = if ssl { "rediss" } else { "redis" };

    let url = format!("{scheme}://{auth}{host}:{port}");
    let redacted_url = format!("{scheme}://{auth_redacted}{host}:{port}");

    Ok((url, redacted_url))
}

/// Parses a Redis connection URL from the given Redis config, returning the
/// full URL and a redacted version with the password replaced by `***`.
///
/// # Panics
///
/// Panics if a non-empty username is provided with a missing or empty password.
#[must_use]
pub fn get_redis_url(config: &impl RedisConnectionConfig) -> (String, String) {
    try_get_redis_url(config).unwrap_or_else(|e| panic!("{e}"))
}

/// Creates a new Redis connection manager based on the provided database `config` and connection name.
///
/// # Errors
///
/// Returns an error if:
/// - Credentials are invalid (a non-empty username with a missing or empty password).
/// - Constructing the Redis client fails.
/// - Establishing or configuring the connection manager fails.
///
/// In case of reconnection issues, the connection will retry reconnection
/// `number_of_retries` times, with an exponentially increasing delay, calculated as
/// `factor * (exponent_base ^ current-try)`, bounded by `max_delay`.
///
/// The new connection will time out operations after `response_timeout` has passed.
/// Each connection attempt to the server will time out after `connection_timeout`.
pub async fn create_redis_connection(
    con_name: &str,
    config: &impl RedisConnectionConfig,
) -> anyhow::Result<redis::aio::ConnectionManager> {
    log::debug!("Creating {con_name} redis connection");
    let (redis_url, redacted_url) = try_get_redis_url(config)?;
    log::debug!("Connecting to {redacted_url}");

    let connection_timeout = Duration::from_secs(u64::from(config.connection_timeout()));
    let response_timeout = Duration::from_secs(u64::from(config.response_timeout()));
    let number_of_retries = config.number_of_retries();
    #[expect(
        clippy::cast_precision_loss,
        reason = "redis connection manager API accepts exponent base as f32"
    )]
    let exponent_base = config.exponent_base() as f32;

    // Use factor as min_delay base for backoff: factor * (exponent_base ^ tries)
    let min_delay = Duration::from_millis(config.factor());
    let max_delay = Duration::from_secs(config.max_delay());

    let client = redis::Client::open(redis_url)?;

    let connection_manager_config = redis::aio::ConnectionManagerConfig::new()
        .set_exponent_base(exponent_base)
        .set_number_of_retries(number_of_retries)
        .set_response_timeout(Some(response_timeout))
        .set_connection_timeout(Some(connection_timeout))
        .set_min_delay(min_delay)
        .set_max_delay(max_delay);

    let mut con = client
        .get_connection_manager_with_config(connection_manager_config)
        .await?;

    let version = get_redis_version(&mut con).await?;
    let min_version = SemVer::parse(REDIS_MIN_VERSION)?;
    let con_msg = format!("Connected to redis v{version}");

    if version >= min_version {
        log::info!("{con_msg}");
    } else {
        log::error!("{con_msg}, but minimum supported version is {REDIS_MIN_VERSION}");
    }

    Ok(con)
}

/// Flushes the entire Redis database for the specified connection.
///
/// # Errors
///
/// Returns an error if the FLUSHDB command fails.
pub async fn flush_redis(
    con: &mut redis::aio::ConnectionManager,
) -> anyhow::Result<(), RedisError> {
    redis::cmd(REDIS_FLUSHDB).exec_async(con).await
}

/// Parse the stream key from the given identifiers and config.
#[must_use]
pub fn get_stream_key(
    trader_id: TraderId,
    instance_id: UUID4,
    config: &MessageBusConfig,
) -> String {
    let mut stream_key = String::new();

    if config.use_trader_prefix {
        stream_key.push_str("trader-");
    }

    if config.use_trader_id {
        stream_key.push_str(trader_id.as_str());
        stream_key.push(REDIS_DELIMITER);
    }

    if config.use_instance_id {
        write!(stream_key, "{instance_id}").expect("writing to String cannot fail");
        stream_key.push(REDIS_DELIMITER);
    }

    stream_key.push_str(&config.streams_prefix);
    stream_key
}

async fn get_redis_version(conn: &mut redis::aio::ConnectionManager) -> anyhow::Result<SemVer> {
    let info: String = redis::cmd("INFO").query_async(conn).await?;
    let Some(version_str) = info.lines().find_map(|line| {
        if line.starts_with("redis_version:") {
            line.split(':').nth(1).map(|s| s.trim().to_string())
        } else {
            None
        }
    }) else {
        anyhow::bail!("Redis version not available");
    };

    SemVer::parse(&version_str)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::*;
    use crate::redis::cache::RedisCacheConfig;

    #[rstest]
    fn test_get_redis_url_default_values() {
        let config: RedisCacheConfig = serde_json::from_value(json!({})).unwrap();
        let (url, redacted_url) = get_redis_url(&config);
        assert_eq!(url, "redis://127.0.0.1:6379");
        assert_eq!(redacted_url, "redis://127.0.0.1:6379");
    }

    #[rstest]
    fn test_get_redis_url_password_only() {
        // Username omitted, but password present
        let config_json = json!({
            "host": "example.com",
            "port": 6380,
            "password": "secretpw",
        });
        let config: RedisCacheConfig = serde_json::from_value(config_json).unwrap();
        let (url, redacted_url) = get_redis_url(&config);
        assert_eq!(url, "redis://:secretpw@example.com:6380");
        assert_eq!(redacted_url, "redis://:***@example.com:6380");
    }

    #[rstest]
    fn test_get_redis_url_full_config_with_ssl() {
        let config_json = json!({
            "host": "example.com",
            "port": 6380,
            "username": "user",
            "password": "pass",
            "ssl": true,
        });
        let config: RedisCacheConfig = serde_json::from_value(config_json).unwrap();
        let (url, redacted_url) = get_redis_url(&config);
        assert_eq!(url, "rediss://user:pass@example.com:6380");
        assert_eq!(redacted_url, "rediss://user:***@example.com:6380");
    }

    #[rstest]
    fn test_get_redis_url_full_config_without_ssl() {
        let config_json = json!({
            "host": "example.com",
            "port": 6380,
            "username": "username",
            "password": "password",
            "ssl": false,
        });
        let config: RedisCacheConfig = serde_json::from_value(config_json).unwrap();
        let (url, redacted_url) = get_redis_url(&config);
        assert_eq!(url, "redis://username:password@example.com:6380");
        assert_eq!(redacted_url, "redis://username:***@example.com:6380");
    }

    #[rstest]
    fn test_get_redis_url_missing_username_and_password() {
        let config_json = json!({
            "host": "example.com",
            "port": 6380,
            "ssl": false,
        });
        let config: RedisCacheConfig = serde_json::from_value(config_json).unwrap();
        let (url, redacted_url) = get_redis_url(&config);
        assert_eq!(url, "redis://example.com:6380");
        assert_eq!(redacted_url, "redis://example.com:6380");
    }

    #[rstest]
    #[case(None)]
    #[case(Some(""))]
    fn test_try_get_redis_url_username_without_password_errors(#[case] password: Option<&str>) {
        let config_json = json!({
            "host": "example.com",
            "port": 6380,
            "username": "user",
            "password": password,
        });
        let config: RedisCacheConfig = serde_json::from_value(config_json).unwrap();

        let err = try_get_redis_url(&config).unwrap_err();
        assert!(
            err.to_string()
                .contains("username supplied without password")
        );
    }

    #[rstest]
    fn test_get_redis_url_ssl_default_false() {
        let config_json = json!({
            "host": "example.com",
            "port": 6380,
            "username": "username",
            "password": "password",
            // "ssl" is intentionally omitted to test default behavior
        });
        let config: RedisCacheConfig = serde_json::from_value(config_json).unwrap();
        let (url, redacted_url) = get_redis_url(&config);
        assert_eq!(url, "redis://username:password@example.com:6380");
        assert_eq!(redacted_url, "redis://username:***@example.com:6380");
    }

    #[rstest]
    fn test_get_redis_url_redacts_whole_password(
        #[values("a", "ab", "abc", "abcd", "abcde", "pä", "pässwort", "größe")] password: &str,
        #[values(None, Some("user"))] username: Option<&str>,
    ) {
        let config_json = json!({
            "host": "example.com",
            "port": 6380,
            "username": username,
            "password": password,
        });
        let config: RedisCacheConfig = serde_json::from_value(config_json).unwrap();
        let username = username.unwrap_or_default();

        let (url, redacted_url) = get_redis_url(&config);

        assert_eq!(
            url,
            format!("redis://{username}:{password}@example.com:6380")
        );
        assert_eq!(
            redacted_url,
            format!("redis://{username}:***@example.com:6380")
        );
    }

    #[rstest]
    fn test_get_stream_key_with_trader_prefix_and_instance_id() {
        let trader_id = TraderId::from("tester-123");
        let instance_id = UUID4::new();
        let config = MessageBusConfig {
            use_instance_id: true,
            ..Default::default()
        };

        let key = get_stream_key(trader_id, instance_id, &config);
        assert_eq!(key, format!("trader-tester-123:{instance_id}:stream"));
    }

    #[rstest]
    fn test_get_stream_key_without_trader_prefix_or_instance_id() {
        let trader_id = TraderId::from("tester-123");
        let instance_id = UUID4::new();
        let config = MessageBusConfig {
            use_trader_prefix: false,
            use_trader_id: false,
            ..Default::default()
        };

        let key = get_stream_key(trader_id, instance_id, &config);
        assert_eq!(key, "stream".to_string());
    }

    #[rstest]
    fn test_get_index_key_without_prefix() {
        let key = "index:order_position";
        assert_eq!(get_index_key(key).unwrap(), "index:order_position");
    }

    #[rstest]
    fn test_get_index_key_with_trader_prefix() {
        let key = "trader-tester-123:index:order_position";
        assert_eq!(get_index_key(key).unwrap(), "index:order_position");
    }

    #[rstest]
    fn test_get_index_key_with_instance_id() {
        let key = "trader-tester-123:abc-uuid-123:index:order_position";
        assert_eq!(get_index_key(key).unwrap(), "index:order_position");
    }

    #[rstest]
    fn test_get_index_key_invalid() {
        let key = "no_index_pattern";
        assert!(get_index_key(key).is_err());
    }
}
