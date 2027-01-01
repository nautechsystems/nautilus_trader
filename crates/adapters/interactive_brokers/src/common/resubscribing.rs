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

//! Streams that reopen their request after notice 1101 or a lag of the notice stream.
//!
//! `Client::resubscribing` reopens a request after a lost connection and after a 10182, and TWS
//! resumes the other requests on their own ids after the farms confirm back, which can come
//! before a 1102, after it, or with no 1102. A 1101 (restored, data lost) voids the requests,
//! and the library delivers it to the notice stream only, so `resubscribing` watches that stream:
//! on a 1101 it cancels the open request, yields the notice as the gap marker, and opens the
//! request again through the same `open` function. The cancel goes out before the new request.
//!
//! A lag of the notice stream (`Gap::Lagged`) may have evicted a 1101, which voids every request
//! without a trace, so it reopens the request the same way. Depth uses the notice-lag marker to
//! clear its book before the replacement sends a fresh ladder. Other consumers read it as a
//! `Gap::Lagged` item. `DataLost` holds the rule, and the account summary stream applies it too.
//! A notice that is neither a 1101 nor a lag changes nothing.
//!
//! The notice stream opens before the first request, so a 1101 that arrives while the request is
//! being written is seen. A 1101 that arrives before the first read, or while the library is
//! itself reopening a request it sent before the farms were confirmed back, can cost one redundant
//! reopen.
//!
//! Every stream kind the adapter keeps open reads the same way:
//!
//! | Stream kind (library item)                   | Adapter sites                       | On 1101 or notice lag                |
//! | -------------------------------------------- | ----------------------------------- | ------------------------------------ |
//! | market data (`TickTypes`)                    | quotes, index prices, option greeks | cancel, yield the marker, open again |
//! | tick-by-tick last (`TickLast`)               | trades                              | cancel, yield the marker, open again |
//! | tick-by-tick bid and ask (`TickBidAsk`)      | quotes                              | cancel, yield the marker, open again |
//! | real-time bars (`Bar`)                       | bars                                | cancel, yield the marker, open again |
//! | keep-up-to-date bars (`HistoricalDataFrame`) | bars                                | cancel, yield the marker, open again |
//! | market depth (`MarketDepths`)                | depth                               | cancel, yield the marker, open again |
//! | PnL (`PnL`)                                  | account PnL                         | cancel, yield the marker, open again |
//!
//! # Evidence
//!
//! Each row is ASSUMED: no capture of a 1101 exists. Paper TWS, 2026-11-30, cuts of 15 s to 20 min:
//! every cut ended in a 1102 or no restore notice, never a 1101, and the API socket never
//! dropped. Those cuts OBSERVED that each kind but keep-up-to-date bars resumed on its own id when
//! its farm returned, and that a 10182 reaches only the keep-up-to-date requests of the HMDS farm
//! that broke, which `resubscribing` reopens once with the whole outage in the first batch. The
//! notice lag rule rests on the library's statement that a lost 1101 voids every market data
//! request server-side. The probe, one for every row: an outage that ends in 1101. End an
//! internet outage in a 1101 rather than a 1102 and watch whether each kind of request is
//! answered on its id, and whether TWS answers the cancel of a request opened before the 1101.
//!
//! # A request the library ends itself
//!
//! `opened` holds a clone of the library's subscription, and the request stays open at TWS while
//! any clone lives. Only a keep-up-to-date bar request ends with a 10182 ("Keep-up-to-date bars
//! after an internet cut" in rust-ibapi's `docs/wire-facts/market-data.md`). The library yields
//! the interruption after the items TWS sent before the 10182. It drops its subscription and waits without a time limit for recovery in the
//! client's `LinkState`. Notices and notice-stream lag wake the recovery check. The adapter
//! forwards the 10182 as a notice in that same position. After reopening, the library yields
//! `Gap::LiveUpdatesLost` within the same session or `Gap::Reconnected` after a socket reconnect.
//!
//! | Case                                                                       | `resubscribing` does                                                                                  | Library does                                                                                            | Evidence                                                                                          |
//! | -------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
//! | a 10182 ends the request                                                  | yields it as the gap marker and keeps the clone                                                       | drains earlier items, yields the interruption, then waits to reopen                                     | LIBRARY: `subscriptions/resubscribe.rs`                                                         |
//! | the library opens the request again                                        | cancels the clone it holds, then lets it go out                                                       | writes the new request                                                                                  | LIBRARY: `subscriptions/async.rs` `cancel`, `Drop for RequestState`                               |
//! | a 1102 or a 2106 for every HMDS farm that broke since the request opened   | nothing                                                                                               | reopens; TWS answers the new request                                                                    | LIBRARY: `farm_recovery.rs`; "Keep-up-to-date bars after an internet cut"                         |
//! | a 1101                                                                     | takes the clone, cancels it, yields the 1101 as the gap marker, replaces the library stream           | the replaced stream is dropped, so a library that waits never reopens; the new stream opens the request | ADAPTER: the `data_lost` arm of `resubscribing`                                                   |
//! | a 2107 clears the last HMDS farm still broken since the open              | nothing                                                                                               | reopens; TWS can hold the request until the farm is back                                               | LIBRARY: `farm_recovery.rs` `recovery`; "Historical requests sent during an internet cut are held" |
//! | the library's notice stream lags                                          | nothing for the library's notice stream                                                               | rechecks `LinkState` and keeps waiting if recovery is pending                                         | LIBRARY: `subscriptions/resubscribe.rs` `State::Waiting`                                         |
//!
//! The ended request's cancel goes out before the reopened request, except after a socket
//! reconnect, when none is written: the library skips the cancel of a request whose session
//! ended (`subscriptions/async.rs` `pending_cancel`, session generation mismatch). The library's
//! copy is gone when it opens again, so the cancel of the clone writes it, awaited, before the new
//! request. A clone dropped at the 10182 would leave the cancel to the drop of the library's copy,
//! which spawns it, so an immediate reopen when `LinkState` already shows recovery could go out
//! first. TWS answered a cancel after a 10182 with 366 (same section). The marker comes when
//! the outage starts, so a consumer can hold what the replay will correct; the library's own gap
//! comes at the reopen. If TWS holds the new request until the farm is back, the bar stream can
//! warn that the request sent no bars while the farm is still recovering.

use std::{future::Future, pin::Pin, sync::Arc};

use futures_util::{Stream, StreamExt, stream};
use ibapi::{
    Client, Error,
    notices::{Notice, NoticeEvent, NoticeStream},
    subscriptions::{
        Gap, Resubscribable, ResubscriptionItem as IbResubscriptionItem, Subscription,
        SubscriptionItem,
    },
};
use nautilus_common::live::get_runtime;
use parking_lot::Mutex;

use super::consts::CONNECTIVITY_RESTORED_DATA_LOST_CODE;

pub(crate) type ItemStream<'a, I> = Pin<Box<dyn Stream<Item = I> + Send + 'a>>;

pub(crate) enum ResubscriptionItem<T> {
    Subscription(Result<SubscriptionItem<T>, Error>),
    NoticeLagged(Gap),
}

impl<T> From<Result<SubscriptionItem<T>, Error>> for ResubscriptionItem<T> {
    fn from(item: Result<SubscriptionItem<T>, Error>) -> Self {
        Self::Subscription(item)
    }
}

impl<T> From<ResubscriptionItem<T>> for Result<SubscriptionItem<T>, Error> {
    fn from(item: ResubscriptionItem<T>) -> Self {
        match item {
            ResubscriptionItem::Subscription(item) => item,
            ResubscriptionItem::NoticeLagged(gap) => Ok(SubscriptionItem::Gap(gap)),
        }
    }
}

struct DataLostStream<'a, T: Resubscribable, F> {
    client: &'a Client,
    opened: &'a Mutex<Option<Subscription<T>>>,
    open: Arc<Mutex<F>>,
    notices: NoticeStream,
    items: ItemStream<'a, Result<SubscriptionItem<T>, Error>>,
}

/// Streams the items of the subscriptions `open` returns, as `Client::resubscribing` does, and
/// reopens the request after a 1101. `opened` holds a clone of the subscription the library
/// holds, which every reopen cancels first; the caller cancels it too when it reopens the stream
/// itself. A queued 10182 follows the updates TWS sent before it.
pub(crate) fn resubscribing<'a, T, F, Fut>(
    client: &'a Client,
    opened: &'a Mutex<Option<Subscription<T>>>,
    open: F,
) -> ItemStream<'a, Result<SubscriptionItem<T>, Error>>
where
    T: Resubscribable + Send + Sync + 'static,
    F: FnMut() -> Fut + Send + 'a,
    Fut: Future<Output = Result<Subscription<T>, Error>> + Send + 'a,
{
    resubscribing_items(client, opened, open)
}

pub(crate) fn resubscribing_items<'a, T, F, Fut, I>(
    client: &'a Client,
    opened: &'a Mutex<Option<Subscription<T>>>,
    open: F,
) -> ItemStream<'a, I>
where
    T: Resubscribable + Send + Sync + 'static,
    F: FnMut() -> Fut + Send + 'a,
    Fut: Future<Output = Result<Subscription<T>, Error>> + Send + 'a,
    I: From<ResubscriptionItem<T>>,
{
    let notices = client.notice_stream();
    let open = Arc::new(Mutex::new(open));
    let items = reopened_items(client, opened, &open);
    let state = DataLostStream {
        client,
        opened,
        open,
        notices,
        items,
    };

    Box::pin(stream::unfold(state, |mut state| async move {
        let item: Option<ResubscriptionItem<T>> = tokio::select! {
            biased;
            lost = data_lost(&mut state.notices) => {
                if let DataLost::Lagged(gap) = &lost {
                    log::info!("IB notice stream lagged ({gap}); requesting the stream again");
                }
                let invalidated = state.opened.lock().take();
                if let Some(subscription) = invalidated {
                    cancel_recovery_subscription(subscription).await;
                }
                state.items = reopened_items(state.client, state.opened, &state.open);
                Some(match lost {
                    DataLost::Notice(notice) => Ok(SubscriptionItem::Notice(notice)).into(),
                    DataLost::Lagged(gap) => ResubscriptionItem::NoticeLagged(gap),
                })
            }
            item = state.items.next() => item.map(Into::into),
        };

        item.map(|item| (item.into(), state))
    }))
}

fn reopened_items<'a, T, F, Fut>(
    client: &'a Client,
    opened: &'a Mutex<Option<Subscription<T>>>,
    open: &Arc<Mutex<F>>,
) -> ItemStream<'a, Result<SubscriptionItem<T>, Error>>
where
    T: Resubscribable + Send + Sync + 'static,
    F: FnMut() -> Fut + Send + 'a,
    Fut: Future<Output = Result<Subscription<T>, Error>> + Send + 'a,
{
    let open = Arc::clone(open);

    let events = client.resubscribing_with_interruptions(move || {
        let open = Arc::clone(&open);

        async move {
            // The library has dropped its copy of the request it replaces, which the clone holds
            // open until this cancel
            let replaced = opened.lock().take();
            if let Some(subscription) = replaced {
                cancel_recovery_subscription(subscription).await;
            }
            let request = (open.lock())();
            let subscription = request.await?;
            *opened.lock() = Some(subscription.clone());
            Ok(subscription)
        }
    });

    Box::pin(events.map(|event| {
        event.map(|item| match item {
            IbResubscriptionItem::Interrupted { notice, .. } => SubscriptionItem::Notice(notice),
            IbResubscriptionItem::Item(item) => item,
        })
    }))
}

pub(crate) async fn cancel_recovery_subscription<T>(subscription: Subscription<T>)
where
    T: Resubscribable + Send + Sync + 'static,
{
    // The library marks the request cancelled before writing. Unsubscribe can drop this
    // waiter, so the write owns only the subscription and ends when the transport closes.
    let task = get_runtime().spawn(async move { subscription.cancel().await });

    if let Err(e) = task.await {
        log::warn!("IB recovery cancel task did not complete: {e}");
    }
}

/// What shows that the requests of a client lost their data: a 1101, or a lag of the notice
/// stream, which may have evicted one.
pub(crate) enum DataLost {
    Notice(Notice),
    Lagged(Gap),
}

impl From<DataLost> for Error {
    fn from(lost: DataLost) -> Self {
        match lost {
            DataLost::Notice(notice) => Self::Notice(notice),
            DataLost::Lagged(gap) => Self::Gap(gap),
        }
    }
}

/// Resolves with the first [`DataLost`] of the notice stream, and never if it closes.
pub(crate) async fn data_lost(notices: &mut NoticeStream) -> DataLost {
    loop {
        match notices.next().await {
            Some(NoticeEvent::Notice(notice))
                if notice.code == CONNECTIVITY_RESTORED_DATA_LOST_CODE =>
            {
                return DataLost::Notice(notice);
            }
            Some(NoticeEvent::Gap(gap @ Gap::Lagged { .. })) => return DataLost::Lagged(gap),
            Some(_) => {}
            None => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests;
