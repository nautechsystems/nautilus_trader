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

//! Shared IB API client connection per (host, port, `client_id`).
//!
//! Data, execution, and historical clients use a single TCP connection per logical
//! connection to avoid client ID conflicts and redundant connections.

use std::{
    collections::HashMap,
    fmt::Debug,
    future::Future,
    net::SocketAddr,
    ops::Deref,
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::Context;
use ibapi::{Error, client::Client, market_data::historical::HistoricalPacer};
use parking_lot::Mutex;
use ustr::Ustr;

/// Key for the connection registry: (host, port, `client_id`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ConnectionKey(String, u16, i32);

enum RegistryEntry<T> {
    Connected {
        client: Arc<T>,
        ref_count: u32,
    },
    Connecting {
        flight: Arc<InFlight<T>>,
        ref_count: u32,
    },
}

struct InFlight<T> {
    result: Mutex<Option<Result<Arc<T>, String>>>,
    notify: tokio::sync::Notify,
}

impl<T> Default for InFlight<T> {
    fn default() -> Self {
        Self {
            result: Mutex::new(None),
            notify: tokio::sync::Notify::new(),
        }
    }
}

impl<T> InFlight<T> {
    fn complete(&self, result: Result<Arc<T>, String>) {
        *self.result.lock() = Some(result);
        self.notify.notify_waiters();
    }

    async fn wait(&self) -> anyhow::Result<Arc<T>> {
        loop {
            let notified = self.notify.notified();

            if let Some(result) = self.result.lock().clone() {
                return result.map_err(anyhow::Error::msg);
            }

            notified.await;
        }
    }
}

struct SharedRegistry<T> {
    entries: Mutex<HashMap<ConnectionKey, RegistryEntry<T>>>,
}

impl<T> Default for SharedRegistry<T> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<T> SharedRegistry<T> {
    async fn acquire<Connect, ConnectFuture, IsLive>(
        &self,
        key: ConnectionKey,
        is_live: IsLive,
        connect: Connect,
    ) -> anyhow::Result<Arc<T>>
    where
        Connect: FnOnce() -> ConnectFuture,
        ConnectFuture: Future<Output = anyhow::Result<T>>,
        IsLive: Fn(&T) -> bool,
    {
        let (flight, should_connect) = {
            let mut entries = self.entries.lock();

            match entries.get_mut(&key) {
                Some(RegistryEntry::Connected { client, ref_count }) if is_live(client) => {
                    *ref_count = ref_count
                        .checked_add(1)
                        .context("Shared IB client reference count overflow")?;
                    return Ok(Arc::clone(client));
                }
                Some(RegistryEntry::Connecting { flight, .. }) => (Arc::clone(flight), false),
                Some(RegistryEntry::Connected { .. }) | None => {
                    let flight = Arc::new(InFlight::default());
                    entries.insert(
                        key.clone(),
                        RegistryEntry::Connecting {
                            flight: Arc::clone(&flight),
                            ref_count: 1,
                        },
                    );

                    (flight, true)
                }
            }
        };

        if !should_connect {
            let client = flight.wait().await?;
            let mut entries = self.entries.lock();
            match entries.get_mut(&key) {
                Some(RegistryEntry::Connected {
                    client: current,
                    ref_count,
                }) if Arc::ptr_eq(current, &client) => {
                    *ref_count = ref_count
                        .checked_add(1)
                        .context("Shared IB client reference count overflow")?;
                }
                None => {
                    entries.insert(
                        key,
                        RegistryEntry::Connected {
                            client: Arc::clone(&client),
                            ref_count: 1,
                        },
                    );
                }
                _ => anyhow::bail!("Shared IB client was replaced while acquisition was waiting"),
            }

            return Ok(client);
        }

        let mut guard = ConnectGuard {
            registry: self,
            key: key.clone(),
            flight: Arc::clone(&flight),
            armed: true,
        };

        let result = connect().await.map(Arc::new).map_err(|e| format!("{e:#}"));
        {
            let mut entries = self.entries.lock();

            let ref_count = match entries.get(&key) {
                Some(RegistryEntry::Connecting {
                    flight: current,
                    ref_count,
                }) if Arc::ptr_eq(current, &flight) => *ref_count,
                _ => anyhow::bail!("Shared IB client in-flight registry entry was replaced"),
            };

            match &result {
                Ok(client) => {
                    entries.insert(
                        key.clone(),
                        RegistryEntry::Connected {
                            client: Arc::clone(client),
                            ref_count,
                        },
                    );
                }
                Err(_) => {
                    entries.remove(&key);
                }
            }
        }

        flight.complete(result.clone());
        guard.armed = false;
        result.map_err(anyhow::Error::msg)
    }

    fn release(&self, key: &ConnectionKey, client: &Arc<T>) {
        let mut entries = self.entries.lock();

        let Some(RegistryEntry::Connected {
            client: registered,
            ref_count,
        }) = entries.get_mut(key)
        else {
            return;
        };

        if !Arc::ptr_eq(registered, client) {
            return;
        }

        *ref_count = ref_count.saturating_sub(1);
        if *ref_count == 0 {
            entries.remove(key);
        }
    }

    fn ref_count(&self, key: &ConnectionKey) -> Option<u32> {
        match self.entries.lock().get(key) {
            Some(
                RegistryEntry::Connected { ref_count, .. }
                | RegistryEntry::Connecting { ref_count, .. },
            ) => Some(*ref_count),
            None => None,
        }
    }
}

/// Fails the in-flight connect when the winning `acquire` future is dropped mid-connect,
/// so waiters error out and the key can be reacquired instead of hanging forever.
struct ConnectGuard<'a, T> {
    registry: &'a SharedRegistry<T>,
    key: ConnectionKey,
    flight: Arc<InFlight<T>>,
    armed: bool,
}

impl<T> Drop for ConnectGuard<'_, T> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let mut entries = self.registry.entries.lock();
        if let Some(RegistryEntry::Connecting { flight, .. }) = entries.get(&self.key)
            && Arc::ptr_eq(flight, &self.flight)
        {
            entries.remove(&self.key);
        }

        drop(entries);
        self.flight
            .complete(Err(String::from("Shared IB client connect was cancelled")));
    }
}

/// How long before the connection timeout ends the first connect stops retrying, leaving its
/// last attempt, which ibapi starts as the retry budget ends, time to fail. A refused port or a
/// reset handshake fails within it, so the attempt's error, or TWS's notice 10141, is reported
/// rather than a timeout.
const FIRST_CONNECT_LAST_ATTEMPT: Duration = Duration::from_secs(5);

/// Global registry: one shared client per (host, port, `client_id`) with ref count.
static REGISTRY: LazyLock<Arc<SharedRegistry<Client>>> =
    LazyLock::new(|| Arc::new(SharedRegistry::default()));

#[derive(Debug, Eq, Hash, PartialEq)]
enum HistoricalPacingScope {
    Account(Ustr),
    Endpoint(SocketAddr),
}

static HISTORICAL_PACERS: LazyLock<Mutex<HashMap<HistoricalPacingScope, HistoricalPacer>>> =
    LazyLock::new(Mutex::default);

/// Handle to a shared IB client; when dropped, ref count is decremented and the
/// connection is removed from the registry when the count reaches zero.
pub struct SharedClientHandle {
    client: Arc<Client>,
    registry: Arc<SharedRegistry<Client>>,
    key: ConnectionKey,
}

impl Debug for SharedClientHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(SharedClientHandle))
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl SharedClientHandle {
    fn new(client: Arc<Client>, registry: Arc<SharedRegistry<Client>>, key: ConnectionKey) -> Self {
        Self {
            client,
            registry,
            key,
        }
    }

    /// Returns a reference to the underlying `Arc<Client>` for call sites that need it.
    pub fn as_arc(&self) -> &Arc<Client> {
        &self.client
    }
}

impl Deref for SharedClientHandle {
    type Target = Client;

    fn deref(&self) -> &Self::Target {
        self.client.as_ref()
    }
}

impl Drop for SharedClientHandle {
    fn drop(&mut self) {
        self.registry.release(&self.key, &self.client);
    }
}

/// Returns a handle to the shared IB client for the given (host, port, `client_id`).
/// If a connection already exists, its ref count is incremented and the same client
/// is returned. Otherwise a new connection is established and registered, bounding each
/// one-shot request with `one_shot_timeout` (`ClientBuilder::one_shot_timeout`).
///
/// # Errors
///
/// Returns an error if connecting to IB Gateway/TWS fails.
pub async fn get_or_connect(
    host: &str,
    port: u16,
    client_id: i32,
    connection_timeout_secs: u64,
    one_shot_timeout: Duration,
    max_reconnect_attempts: Option<u32>,
) -> anyhow::Result<SharedClientHandle> {
    get_or_connect_for_account(
        host,
        port,
        client_id,
        connection_timeout_secs,
        one_shot_timeout,
        max_reconnect_attempts,
        None,
    )
    .await
}

pub(crate) async fn get_or_connect_for_account(
    host: &str,
    port: u16,
    client_id: i32,
    connection_timeout_secs: u64,
    one_shot_timeout: Duration,
    max_reconnect_attempts: Option<u32>,
    account: Option<Ustr>,
) -> anyhow::Result<SharedClientHandle> {
    let key = ConnectionKey(host.to_string(), port, client_id);
    let registry = Arc::clone(&REGISTRY);

    log::debug!(
        "Acquiring shared IB client (host={host}, port={port}, client_id={client_id}, timeout_secs={connection_timeout_secs})"
    );

    let address = format!("{host}:{port}");
    let connect_timeout = Duration::from_secs(connection_timeout_secs);

    let client = registry
        .acquire(key.clone(), client_is_live, || async move {
            log::debug!(
                "Establishing shared IB connection to {address} with timeout {connect_timeout:?}"
            );
            let mut builder = Client::builder()
                .address(&address)
                .client_id(client_id)
                .one_shot_timeout(one_shot_timeout);

            // ibapi retries a first connect that a starting TWS turns away, within the timeout
            if let Some(budget) = first_connect_retry_budget(connect_timeout) {
                builder = builder.connect_retry_for(budget);
            }

            if let Some(attempts) = max_reconnect_attempts {
                builder = builder.max_reconnect_attempts(attempts);
            }
            let connect = async {
                let pacer = historical_pacer(account, &address).await?;
                builder
                    .historical_pacer(pacer)
                    .connect()
                    .await
                    .map_err(connection_error)
                    .context("Failed to connect to IB Gateway/TWS")
            };

            match tokio::time::timeout(connect_timeout, connect).await {
                Ok(result) => result,
                Err(_) => anyhow::bail!(
                    "Timed out connecting to IB Gateway/TWS within the connection timeout of {connection_timeout_secs}s; verify socket API settings and use a TWS/IB Gateway version supported by the IB integration guide"
                ),
            }
        })
        .await?;

    if registry.ref_count(&key).is_some_and(|count| count > 1) {
        log::debug!("Reusing shared IB client (host={host}, port={port}, client_id={client_id})");
    }

    // A reused client can be reconnecting; it is handed out once connected again. Dropping the
    // handle on failure releases the reference
    let handle = SharedClientHandle::new(client, registry, key);
    match tokio::time::timeout(connect_timeout, handle.wait_connected()).await {
        Ok(Ok(())) => Ok(handle),
        Ok(Err(e)) => Err(anyhow::Error::new(e).context("Shared IB client did not reconnect")),
        Err(_) => anyhow::bail!(
            "Timed out waiting for the shared IB client to reconnect after {connection_timeout_secs}s"
        ),
    }
}

async fn historical_pacer(account: Option<Ustr>, address: &str) -> anyhow::Result<HistoricalPacer> {
    let scope = if let Some(account) = account {
        HistoricalPacingScope::Account(account)
    } else {
        // Pick the same IPv4 key when localhost resolves to both loopback families
        let endpoint = tokio::net::lookup_host(address)
            .await
            .context("Failed to resolve the IB Gateway/TWS endpoint")?
            .min()
            .context("No socket addresses resolved for IB Gateway/TWS")?;
        HistoricalPacingScope::Endpoint(endpoint)
    };
    Ok(HISTORICAL_PACERS.lock().entry(scope).or_default().clone())
}

// The first connect's retry budget: the connection timeout less the last attempt's margin, or
// `None`, a single attempt, when the timeout leaves no time past the margin
fn first_connect_retry_budget(connect_timeout: Duration) -> Option<Duration> {
    Some(connect_timeout.saturating_sub(FIRST_CONNECT_LAST_ATTEMPT))
        .filter(|budget| !budget.is_zero())
}

// A client that is connected or still reconnecting stays the key's client: a second connection
// under its client ID would replace it at TWS. Only one whose reconnect gave up or that shut
// down is replaced
fn client_is_live(client: &Client) -> bool {
    futures_util::FutureExt::now_or_never(client.wait_connected()).is_none_or(|state| state.is_ok())
}

fn connection_error(e: Error) -> anyhow::Error {
    match e {
        Error::ServerVersion {
            required, actual, ..
        } => anyhow::anyhow!(
            "TWS/IB Gateway server protocol {actual} is unsupported; server protocol {required} or newer is required. Upgrade TWS/IB Gateway"
        ),
        Error::Notice(notice) => {
            anyhow::anyhow!("TWS/IB Gateway turned the connection away with notice {notice}")
        }
        e => anyhow::Error::new(e),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context as TaskContext, Waker},
    };

    use ibapi::{
        contracts::Contract,
        market_data::historical::{BarSize, ToDuration, WhatToShow},
    };
    use rstest::rstest;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::stubs::{accept_fake_tws, frame_message_id, read_ib_frame};

    #[derive(Debug)]
    struct TestClient;

    #[rstest]
    #[case::configured_account(Some(Ustr::from("DU1234")))]
    #[case::resolved_endpoint(None)]
    #[tokio::test]
    async fn historical_pacing_shares_one_budget(#[case] account: Option<Ustr>) {
        let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first_port = first_listener.local_addr().unwrap().port();
        let (second_listener, second_port) = if account.is_some() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            (Some(listener), port)
        } else {
            (None, first_port)
        };

        let server = tokio::spawn(async move {
            let first = accept_fake_tws(&first_listener).await;
            let second = accept_fake_tws(second_listener.as_ref().unwrap_or(&first_listener)).await;
            (first, second)
        });
        let first = get_or_connect_for_account(
            "127.0.0.1",
            first_port,
            7,
            5,
            Duration::from_secs(5),
            None,
            account,
        )
        .await
        .unwrap();
        let second = get_or_connect_for_account(
            "localhost",
            second_port,
            8,
            5,
            Duration::from_secs(5),
            None,
            account,
        )
        .await
        .unwrap();
        let (mut first_socket, mut second_socket) = server.await.unwrap();
        let contract = Contract::forex("EUR", "USD").build();
        let mut subscriptions = Vec::new();

        for _ in 0..60 {
            let subscription = first
                .historical_data(&contract, BarSize::Sec5)
                .duration(300.seconds())
                .what_to_show(WhatToShow::MidPoint)
                .subscribe_with_updates()
                .await
                .unwrap();
            subscriptions.push(subscription);
            let frame = read_ib_frame(&mut first_socket).await.unwrap();
            assert_eq!(frame_message_id(&frame), 220);
        }

        let request = second
            .historical_data(&contract, BarSize::Sec5)
            .duration(300.seconds())
            .what_to_show(WhatToShow::MidPoint)
            .subscribe_with_updates();
        let paced = tokio::time::timeout(Duration::from_millis(100), request).await;

        drop(subscriptions);
        first.disconnect().await;
        second.disconnect().await;

        assert!(
            paced.is_err(),
            "The second client did not wait for a shared slot"
        );
        assert_eq!(read_ib_frame(&mut second_socket).await, None);
    }

    #[rstest]
    #[tokio::test]
    async fn concurrent_acquire_uses_one_connection_and_reserves_both_references() {
        let registry = Arc::new(SharedRegistry::default());
        let key = ConnectionKey(String::from("127.0.0.1"), 7_497, 42);
        let connect_count = Arc::new(AtomicUsize::new(0));
        let connect_started = Arc::new(tokio::sync::Notify::new());
        let release_connect = Arc::new(tokio::sync::Notify::new());

        let first = {
            let registry = Arc::clone(&registry);
            let key = key.clone();
            let connect_count = Arc::clone(&connect_count);
            let connect_started = Arc::clone(&connect_started);
            let release_connect = Arc::clone(&release_connect);

            tokio::spawn(async move {
                registry
                    .acquire(
                        key,
                        |_| true,
                        || async move {
                            connect_count.fetch_add(1, Ordering::SeqCst);
                            connect_started.notify_one();
                            release_connect.notified().await;
                            Ok::<_, anyhow::Error>(TestClient)
                        },
                    )
                    .await
            })
        };

        connect_started.notified().await;

        let second = registry.acquire(
            key.clone(),
            |_| true,
            || async {
                connect_count.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("second connector must not run")
            },
        );

        tokio::pin!(second);
        assert!(
            second
                .as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop()))
                .is_pending()
        );
        assert_eq!(registry.ref_count(&key), Some(1));

        release_connect.notify_one();

        let first_client = first.await.unwrap().unwrap();
        let second_client = second.await.unwrap();

        assert!(Arc::ptr_eq(&first_client, &second_client));
        assert_eq!(connect_count.load(Ordering::SeqCst), 1);
        assert_eq!(registry.ref_count(&key), Some(2));

        registry.release(&key, &first_client);
        assert_eq!(registry.ref_count(&key), Some(1));
        registry.release(&key, &second_client);
        assert_eq!(registry.ref_count(&key), None);
    }

    #[rstest]
    #[tokio::test]
    async fn cancelled_connect_releases_key_and_fails_waiters() {
        let registry = Arc::new(SharedRegistry::default());
        let key = ConnectionKey(String::from("127.0.0.1"), 7_497, 43);
        let connect_started = Arc::new(tokio::sync::Notify::new());

        let winner = {
            let registry = Arc::clone(&registry);
            let key = key.clone();
            let connect_started = Arc::clone(&connect_started);

            tokio::spawn(async move {
                registry
                    .acquire(
                        key,
                        |_| true,
                        || async move {
                            connect_started.notify_one();
                            std::future::pending::<()>().await;
                            Ok::<_, anyhow::Error>(TestClient)
                        },
                    )
                    .await
            })
        };

        connect_started.notified().await;

        let waiter = registry.acquire(
            key.clone(),
            |_| true,
            || async { anyhow::bail!("waiter must not connect while flight is active") },
        );
        tokio::pin!(waiter);
        assert!(
            waiter
                .as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop()))
                .is_pending()
        );

        winner.abort();
        assert!(winner.await.unwrap_err().is_cancelled());

        let waiter_error = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter must fail fast after cancellation")
            .unwrap_err();
        assert_eq!(
            waiter_error.to_string(),
            "Shared IB client connect was cancelled"
        );
        assert_eq!(registry.ref_count(&key), None);

        let client = registry
            .acquire(
                key.clone(),
                |_| true,
                || async move { Ok::<_, anyhow::Error>(TestClient) },
            )
            .await
            .unwrap();
        assert_eq!(registry.ref_count(&key), Some(1));
        registry.release(&key, &client);
        assert_eq!(registry.ref_count(&key), None);
    }
    #[rstest]
    #[case(1, false)]
    #[case(3, false)]
    #[case(1, true)]
    #[tokio::test]
    async fn cancelled_waiters_do_not_retain_connection(
        #[case] waiter_count: usize,
        #[case] cancel_after_connect: bool,
    ) {
        let registry = SharedRegistry::default();
        let key = ConnectionKey(String::from("127.0.0.1"), 7_497, 44);
        let release_connect = tokio::sync::Notify::new();

        let winner = registry.acquire(
            key.clone(),
            |_| true,
            || async {
                release_connect.notified().await;
                Ok(TestClient)
            },
        );

        tokio::pin!(winner);
        assert!(
            winner
                .as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop()))
                .is_pending()
        );

        let mut waiters = (0..waiter_count)
            .map(|_| {
                Box::pin(registry.acquire(
                    key.clone(),
                    |_| true,
                    || async { anyhow::bail!("waiter must not connect") },
                ))
            })
            .collect::<Vec<_>>();

        for waiter in &mut waiters {
            assert!(
                waiter
                    .as_mut()
                    .poll(&mut TaskContext::from_waker(Waker::noop()))
                    .is_pending()
            );
        }

        if !cancel_after_connect {
            waiters.clear();
        }

        release_connect.notify_one();
        let client = winner.await.unwrap();
        waiters.clear();
        assert_eq!(registry.ref_count(&key), Some(1));
        registry.release(&key, &client);
        assert_eq!(registry.ref_count(&key), None);
    }

    #[rstest]
    #[tokio::test]
    async fn cancelled_old_waiter_preserves_replacement_connection() {
        let registry = SharedRegistry::default();
        let key = ConnectionKey(String::from("127.0.0.1"), 7_497, 45);
        let mut winner = Box::pin(registry.acquire(
            key.clone(),
            |_| true,
            || async { std::future::pending::<anyhow::Result<TestClient>>().await },
        ));
        assert!(
            winner
                .as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop()))
                .is_pending()
        );
        let mut waiter = Box::pin(registry.acquire(
            key.clone(),
            |_| true,
            || async { anyhow::bail!("waiter must not connect") },
        ));
        assert!(
            waiter
                .as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop()))
                .is_pending()
        );
        drop(winner);
        let replacement = registry
            .acquire(key.clone(), |_| true, || async { Ok(TestClient) })
            .await
            .unwrap();
        drop(waiter);
        assert_eq!(registry.ref_count(&key), Some(1));
        registry.release(&key, &replacement);
        assert_eq!(registry.ref_count(&key), None);
    }
    #[rstest]
    #[case(187)]
    #[case(212)]
    #[tokio::test]
    async fn unsupported_server_is_rejected_before_start_api(#[case] server_version: i32) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut magic = [0_u8; 4];
                socket.read_exact(&mut magic).await.unwrap();
                let size = socket.read_u32().await.unwrap();
                let mut version = vec![0_u8; size as usize];
                socket.read_exact(&mut version).await.unwrap();
                let version = String::from_utf8(version).unwrap();
                let response = format!("{server_version}\020260911 12:00:00 UTC\0");
                socket.write_u32(response.len() as u32).await.unwrap();
                socket.write_all(response.as_bytes()).await.unwrap();
                let mut extra = [0_u8; 1];
                let read = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut extra))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(magic, *b"API\0");
                assert_eq!(version.split("..").next(), Some("v213"));
                assert_eq!(
                    read, 0,
                    "unsupported servers must receive no StartApi message"
                );
            }
        });

        let mut errors = Vec::new();
        for _ in 0..2 {
            errors.push(
                get_or_connect("127.0.0.1", port, 917, 1, Duration::from_secs(1), None)
                    .await
                    .unwrap_err()
                    .to_string(),
            );
        }

        server.await.unwrap();
        let expected = format!(
            "Failed to connect to IB Gateway/TWS: TWS/IB Gateway server protocol {server_version} is unsupported; server protocol 213 or newer is required. Upgrade TWS/IB Gateway"
        );
        assert_eq!(errors, vec![expected.clone(), expected]);
        assert_eq!(
            REGISTRY.ref_count(&ConnectionKey("127.0.0.1".to_string(), port, 917)),
            None
        );
    }

    // TWS starting up first resets connections: one before the handshake completes, then one
    // answered with notice 10141 (paper trading disclaimer) and reset. The first connect retries
    // until TWS accepts, within the connection timeout
    #[rstest]
    #[tokio::test]
    async fn first_connect_retries_while_tws_starts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            socket.set_zero_linger().unwrap();
            drop(socket);

            let (mut socket, _) = listener.accept().await.unwrap();
            let mut magic = [0_u8; 4];
            socket.read_exact(&mut magic).await.unwrap();
            crate::stubs::read_ib_frame(&mut socket).await.unwrap();
            let handshake = b"213\x0020260924 12:03:00 UTC\0";
            socket.write_u32(handshake.len() as u32).await.unwrap();
            socket.write_all(handshake).await.unwrap();
            crate::stubs::read_ib_frame(&mut socket).await.unwrap();
            socket
                .write_all(&crate::stubs::error_frame(
                    -1,
                    10141,
                    "Paper trading disclaimer must first be accepted for API connection.",
                ))
                .await
                .unwrap();
            socket.set_zero_linger().unwrap();
            drop(socket);

            let socket = crate::stubs::accept_fake_tws(&listener).await;
            (listener, socket)
        });

        let handle = get_or_connect("127.0.0.1", port, 918, 10, Duration::from_secs(1), None)
            .await
            .unwrap();
        let (_listener, _socket) = server.await.unwrap();

        assert!(handle.is_connected());
    }

    // While TWS restarts it refuses the port; the first connect retries until it listens again
    #[rstest]
    #[tokio::test]
    async fn first_connect_retries_while_port_refused() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };

        let server = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            let socket = crate::stubs::accept_fake_tws(&listener).await;
            (listener, socket)
        });

        let handle = get_or_connect("127.0.0.1", port, 919, 10, Duration::from_secs(1), None)
            .await
            .unwrap();
        let (_listener, _socket) = server.await.unwrap();

        assert!(handle.is_connected());
    }

    // A port that stays refused fails the first connect with the refusal, not a timeout, once
    // its retries end; a 6 s timeout leaves 1 s of retries before the last attempt's margin
    #[rstest]
    #[tokio::test]
    async fn first_connect_fails_when_refused_past_timeout() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };

        let error = get_or_connect("127.0.0.1", port, 920, 6, Duration::from_secs(1), None)
            .await
            .unwrap_err();

        let refused = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
        assert_eq!(
            error.to_string(),
            format!("Failed to connect to IB Gateway/TWS: {refused}")
        );
    }

    // A paper TWS waiting at its disclaimer sends notice 10141 before resetting each connection
    #[rstest]
    #[tokio::test]
    async fn first_connect_fails_with_paper_disclaimer_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut magic = [0_u8; 4];
                socket.read_exact(&mut magic).await.unwrap();
                crate::stubs::read_ib_frame(&mut socket).await.unwrap();
                let handshake = b"213\x0020260924 12:03:00 UTC\0";
                socket.write_u32(handshake.len() as u32).await.unwrap();
                socket.write_all(handshake).await.unwrap();
                crate::stubs::read_ib_frame(&mut socket).await.unwrap();
                socket
                    .write_all(&crate::stubs::error_frame(
                        -1,
                        10141,
                        "Paper trading disclaimer must first be accepted for API connection.",
                    ))
                    .await
                    .unwrap();
                socket.set_zero_linger().unwrap();
                drop(socket);
            }
        });

        // A 6 s timeout leaves 1 s of retries before the last attempt's margin
        let error = get_or_connect("127.0.0.1", port, 921, 6, Duration::from_secs(1), None)
            .await
            .unwrap_err();
        server.abort();

        assert_eq!(
            error.to_string(),
            format!(
                "Failed to connect to IB Gateway/TWS: {}",
                Error::PaperDisclaimerNotAccepted
            )
        );
    }

    #[rstest]
    fn connection_error_names_the_notice_that_ended_the_connect() {
        let error = connection_error(Error::Notice(ibapi::notices::Notice {
            request_id: None,
            code: 326,
            message: "Unable to connect as the client id is already in use.".to_string(),
            error_time: None,
            advanced_order_reject_json: None,
        }));

        assert_eq!(
            error.to_string(),
            "TWS/IB Gateway turned the connection away with notice [326] Unable to connect as the client id is already in use."
        );
    }

    // The first connect retries until the last attempt's margin before the connection timeout
    // ends; a timeout no longer than the margin leaves a single attempt
    #[rstest]
    #[case::normal(Duration::from_secs(30), Some(Duration::from_secs(25)))]
    #[case::tiny(Duration::from_secs(3), None)]
    #[case::margin(Duration::from_secs(5), None)]
    #[case::zero(Duration::ZERO, None)]
    fn first_connect_retry_budget_leaves_the_last_attempt_its_margin(
        #[case] connect_timeout: Duration,
        #[case] expected: Option<Duration>,
    ) {
        assert_eq!(first_connect_retry_budget(connect_timeout), expected);
    }

    // A TWS that accepts the socket and never answers the handshake fails the first connect at
    // the connection timeout itself, and a zero timeout fails it at once rather than as an invalid
    // retry budget; the error names the configured timeout
    #[rstest]
    #[case::zero(0, 924)]
    #[case::tiny(1, 925)]
    #[tokio::test]
    async fn first_connect_times_out_at_the_connection_timeout(
        #[case] connection_timeout_secs: u64,
        #[case] client_id: i32,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let mut sockets = Vec::new();

            loop {
                let (socket, _) = listener.accept().await.unwrap();
                sockets.push(socket);
            }
        });

        let result = tokio::time::timeout(
            Duration::from_secs(4),
            get_or_connect(
                "127.0.0.1",
                port,
                client_id,
                connection_timeout_secs,
                Duration::from_secs(1),
                None,
            ),
        )
        .await;
        server.abort();

        let error = result
            .expect("the connect must end at the connection timeout")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Timed out connecting to IB Gateway/TWS within the connection timeout of {connection_timeout_secs}s; verify socket API settings and use a TWS/IB Gateway version supported by the IB integration guide"
            )
        );
    }

    // A connect for a key whose client is reconnecting reuses that client, as a second
    // connection under the same client ID would replace the first at TWS, and waits for the
    // reconnect within the connection timeout before handing it out
    #[rstest]
    #[case::reconnects(true)]
    #[case::never_reconnects(false)]
    #[tokio::test]
    async fn reconnecting_client_is_reused_once_connected(#[case] reconnects: bool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let client_id = if reconnects { 921 } else { 922 };
        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();
        // Serves the first connection and closes it, then serves the reconnect, or stops
        // listening so every reconnect attempt fails
        let server = tokio::spawn(async move {
            let socket = crate::stubs::accept_fake_tws(&listener).await;
            let _ = drop_rx.await;
            drop(socket);

            if reconnects {
                Some(crate::stubs::accept_fake_tws(&listener).await)
            } else {
                drop(listener);
                None
            }
        });
        let first = get_or_connect(
            "127.0.0.1",
            port,
            client_id,
            5,
            Duration::from_secs(5),
            Some(5),
        )
        .await
        .unwrap();
        drop_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while first.is_connected() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let second = get_or_connect(
            "127.0.0.1",
            port,
            client_id,
            if reconnects { 10 } else { 1 },
            Duration::from_secs(1),
            Some(5),
        )
        .await;

        let key = ConnectionKey(String::from("127.0.0.1"), port, client_id);
        let references = REGISTRY.ref_count(&key);

        if reconnects {
            let second = second.unwrap();
            assert!(Arc::ptr_eq(first.as_arc(), second.as_arc()));
            assert!(second.is_connected());
            assert_eq!(references, Some(2));
        } else {
            assert_eq!(
                second.unwrap_err().to_string(),
                "Timed out waiting for the shared IB client to reconnect after 1s"
            );
            assert_eq!(references, Some(1));
        }
        first.disconnect().await;
        drop(server);
    }
}
