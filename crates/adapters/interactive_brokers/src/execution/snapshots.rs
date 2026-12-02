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

//! Order snapshots requested from Interactive Brokers.

use std::{
    pin::Pin,
    sync::{Arc, LazyLock, Weak},
    task::{Poll, ready},
};

use ahash::AHashMap;
use futures_util::{Stream, StreamExt};
use ibapi::{
    client::Client,
    orders::Orders,
    subscriptions::{Subscription, SubscriptionItem},
};
use parking_lot::Mutex;
use tokio::{
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore},
};

type OrderItem = Result<SubscriptionItem<Orders>, ibapi::Error>;

/// The order snapshots of each IB client, keyed by its address.
static ORDER_SNAPSHOTS: LazyLock<Mutex<AHashMap<usize, OrderSnapshots>>> =
    LazyLock::new(Mutex::default);

fn client_key(client: &Client) -> usize {
    std::ptr::from_ref(client) as usize
}

/// Gives `client` its own order snapshots unless it has them, replacing any left at its address by
/// a dropped client.
pub(super) fn register_client(client: &Arc<Client>) {
    let mut snapshots = ORDER_SNAPSHOTS.lock();
    snapshots.retain(|_, snapshots| {
        snapshots
            .client
            .as_ref()
            .is_none_or(|client| client.strong_count() > 0)
    });

    let registered = snapshots.get(&client_key(client)).is_some_and(|snapshots| {
        snapshots
            .client
            .as_ref()
            .is_some_and(|registered| registered.ptr_eq(&Arc::downgrade(client)))
    });

    if !registered {
        snapshots.insert(
            client_key(client),
            OrderSnapshots {
                client: Some(Arc::downgrade(client)),
                ..OrderSnapshots::default()
            },
        );
    }
}

fn order_snapshots(client: &Client) -> OrderSnapshots {
    ORDER_SNAPSHOTS
        .lock()
        .entry(client_key(client))
        .or_default()
        .clone()
}

/// Requests the account's open orders on `client` once no other open orders snapshot is in flight.
pub(super) async fn open_orders(
    client: &Client,
) -> Result<OrderSnapshot<Subscription<Orders>>, ibapi::Error> {
    let open = order_snapshots(client).open;
    request(open, "open orders", client.all_open_orders()).await
}

/// Requests the account's completed orders on `client` once no other completed orders snapshot is
/// in flight.
pub(super) async fn completed_orders(
    client: &Client,
) -> Result<OrderSnapshot<Subscription<Orders>>, ibapi::Error> {
    let completed = order_snapshots(client).completed;
    request(
        completed,
        "completed orders",
        client.completed_orders(false),
    )
    .await
}

/// The order snapshots in flight on one IB client.
///
/// IB ends every open orders snapshot with the same `OpenOrderEnd`, and every completed orders
/// snapshot with the same `CompletedOrdersEnd`, without a request ID, and `ibapi` delivers each
/// end to every snapshot of its kind. Two snapshots of one kind in flight together both end at the
/// first end, and the later one reads none or only some of its orders.
///
/// So one snapshot of each kind is in flight at a time, from its request until its end can no
/// longer arrive: its stream ended at the end, or the connection ended it. A snapshot dropped
/// before then is drained in the background, and one that fails while IB may still send its end
/// stays in flight for good, so later snapshots of its kind time out rather than read its end.
#[derive(Clone, Debug)]
struct OrderSnapshots {
    client: Option<Weak<Client>>,
    open: Arc<Semaphore>,
    completed: Arc<Semaphore>,
}

impl Default for OrderSnapshots {
    fn default() -> Self {
        Self {
            client: None,
            open: Arc::new(Semaphore::new(1)),
            completed: Arc::new(Semaphore::new(1)),
        }
    }
}

async fn request<S>(
    kind: Arc<Semaphore>,
    name: &'static str,
    request: impl Future<Output = Result<S, ibapi::Error>>,
) -> Result<OrderSnapshot<S>, ibapi::Error>
where
    S: Stream<Item = OrderItem> + Unpin + Send + 'static,
{
    // The semaphore is never closed
    let Ok(permit) = kind.acquire_owned().await else {
        return Err(ibapi::Error::Shutdown);
    };
    let stream = request.await?;
    Ok(OrderSnapshot {
        stream: Some(stream),
        in_flight: InFlight(Some(permit)),
        name,
        draining: false,
    })
}

/// Holds a snapshot's kind in flight until dropped, unless it is kept in flight for good.
#[derive(Debug, Default)]
struct InFlight(Option<OwnedSemaphorePermit>);

impl InFlight {
    fn keep(&mut self, name: &str, cause: &dyn std::fmt::Display) {
        if let Some(permit) = self.0.take() {
            permit.forget();
            tracing::warn!(
                "IB {name} snapshot failed before its end ({cause}), so later {name} snapshots \
                 on this client time out"
            );
        }
    }
}

/// An order snapshot as IB sends it, held in flight until its end can no longer arrive.
#[derive(Debug)]
pub(super) struct OrderSnapshot<S>
where
    S: Stream<Item = OrderItem> + Unpin + Send + 'static,
{
    stream: Option<S>,
    in_flight: InFlight,
    name: &'static str,
    draining: bool,
}

impl<S> Stream for OrderSnapshot<S>
where
    S: Stream<Item = OrderItem> + Unpin + Send + 'static,
{
    type Item = OrderItem;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let Some(stream) = this.stream.as_mut() else {
            return Poll::Ready(None);
        };
        let item = ready!(stream.poll_next_unpin(cx));

        match &item {
            Some(Ok(_)) => return Poll::Ready(item),
            None | Some(Err(ibapi::Error::ConnectionReset | ibapi::Error::Shutdown)) => {
                this.in_flight = InFlight::default();
            }
            Some(Err(e)) => this.in_flight.keep(this.name, e),
        }
        this.stream = None;
        Poll::Ready(item)
    }
}

impl<S> Drop for OrderSnapshot<S>
where
    S: Stream<Item = OrderItem> + Unpin + Send + 'static,
{
    fn drop(&mut self) {
        let Some(stream) = self.stream.take() else {
            return;
        };
        let mut in_flight = std::mem::take(&mut self.in_flight);

        // A drain dropped unfinished, say at runtime shutdown, is not drained again
        let handle = match Handle::try_current() {
            Ok(handle) if !self.draining => handle,
            _ => {
                in_flight.keep(self.name, &"dropped with no runtime to drain it");
                return;
            }
        };

        let mut drain = Self {
            stream: Some(stream),
            in_flight,
            name: self.name,
            draining: true,
        };

        handle.spawn(async move { while drain.next().await.is_some() {} });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::stream;
    use ibapi::orders::OrderData;
    use rstest::rstest;

    use super::*;

    fn channel_stream() -> (
        tokio::sync::mpsc::UnboundedSender<OrderItem>,
        impl Stream<Item = OrderItem> + Unpin + Send + 'static,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        (tx, stream::poll_fn(move |cx| rx.poll_recv(cx)))
    }

    fn order_data() -> SubscriptionItem<Orders> {
        SubscriptionItem::Data(Orders::OrderData(OrderData::default()))
    }

    fn in_flight(kind: &Semaphore) -> bool {
        kind.available_permits() == 0
    }

    #[rstest]
    #[case::end(vec![Ok(order_data())], false)]
    #[case::connection_reset(vec![Ok(order_data()), Err(ibapi::Error::ConnectionReset)], false)]
    #[case::shutdown(vec![Err(ibapi::Error::Shutdown)], false)]
    #[case::failed_before_end(
        vec![Ok(order_data()), Err(ibapi::Error::UnexpectedEndOfStream)],
        true
    )]
    #[tokio::test]
    async fn test_order_snapshot_is_in_flight_until_its_end_can_no_longer_arrive(
        #[case] items: Vec<OrderItem>,
        #[case] expected: bool,
    ) {
        let kind = Arc::new(Semaphore::new(1));
        let mut snapshot = request(Arc::clone(&kind), "open orders", async {
            Ok(stream::iter(items))
        })
        .await
        .unwrap();
        assert!(in_flight(&kind));

        while snapshot.next().await.is_some() {}

        assert_eq!(in_flight(&kind), expected);
    }

    #[rstest]
    #[tokio::test]
    async fn test_dropped_order_snapshot_is_drained_before_it_settles() {
        let kind = Arc::new(Semaphore::new(1));
        let (tx, rx) = channel_stream();
        let mut snapshot = request(Arc::clone(&kind), "open orders", async { Ok(rx) })
            .await
            .unwrap();
        tx.send(Ok(order_data())).unwrap();
        tx.send(Ok(order_data())).unwrap();

        snapshot.next().await.unwrap().unwrap();
        drop(snapshot);
        tokio::task::yield_now().await;
        assert!(in_flight(&kind));

        drop(tx);
        let _settled = tokio::time::timeout(Duration::from_secs(1), kind.acquire())
            .await
            .unwrap()
            .unwrap();
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_order_snapshot_is_requested_after_the_one_in_flight(
        #[values(false, true)] other_ends: bool,
    ) {
        let kind = Arc::new(Semaphore::new(1));
        let (tx, rx) = channel_stream();
        let other = request(Arc::clone(&kind), "open orders", async { Ok(rx) })
            .await
            .unwrap();
        let requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let next = {
            let requested = Arc::clone(&requested);
            request(Arc::clone(&kind), "open orders", async move {
                requested.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(stream::iter(vec![Ok(order_data())]))
            })
        };

        let next = tokio::spawn(tokio::time::timeout(Duration::from_secs(2), next));

        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!requested.load(std::sync::atomic::Ordering::Relaxed));

        if other_ends {
            drop(tx);
            drop(other);
            next.await.unwrap().unwrap().unwrap();
            assert!(requested.load(std::sync::atomic::Ordering::Relaxed));
        } else {
            assert!(next.await.unwrap().is_err());
            assert!(!requested.load(std::sync::atomic::Ordering::Relaxed));
            drop(other);
        }
    }
}
