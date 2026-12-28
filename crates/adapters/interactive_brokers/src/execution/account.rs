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

//! Account management for Interactive Brokers execution client.
//!
//! Each account summary snapshot can also drain one `reqAccountUpdates` dump. If TWS leaves
//! the dump open, the adapter cancels it at the request timeout, logs the failure, and still
//! uses the summary. Each later snapshot can start a fresh dump with its own timeout.
//!
//! Without a configured base currency, the balances of the account state are the cash of IB's
//! ledger in each currency, which `reqAccountUpdatesMulti` serves beside the account summary.
//! The summary still supplies the free balance of the base currency, the margins, and `info`.

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use ibapi::{
    accounts::{
        AccountGroup, AccountId as IbAccountId, AccountMultiValue, AccountSummary,
        AccountSummarySnapshot, AccountSummarySnapshots, AccountSummaryTags, AccountUpdate,
        AccountUpdateMulti, AccountValue, LedgerOnly,
    },
    client::Client,
    contracts::Contract,
    notices::NoticeStream,
    prelude::{StreamExt, SubscriptionItemStreamExt},
    subscriptions::{Gap, SubscriptionItem},
};
use indexmap::IndexMap;
use nautilus_common::live::get_runtime;
use nautilus_core::Params;
use nautilus_live::task::TaskGroup;
use nautilus_model::{
    enums::CurrencyType,
    events::account::state::{
        BALANCES_ACCRUED_INFO_KEY, BALANCES_ARE_CASH_INFO_KEY, BALANCES_ARE_EQUITY_INFO_KEY,
        BALANCES_SNAPSHOT_COMPLETE_INFO_KEY,
    },
    identifiers::AccountId,
    types::{AccountBalance, Currency, MarginBalance, Money},
};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::common::{
    consts::CONNECTIVITY_RESTORED_DATA_LOST_CODE,
    resubscribing::{cancel_recovery_subscription, data_lost, resubscribing},
};

/// Derives the raw IB account code sent to TWS from the configured `account_id`.
///
/// A configured bare code such as `DU123456` is used as is. A configured composite Nautilus
/// account ID such as `IB-DU123456`, or no configured value, falls back to the segment of
/// `account_id` after its last hyphen, because IB account codes contain no hyphen while client
/// names such as `IB-TEST` may.
pub(crate) fn ib_account_code(configured: Option<&str>, account_id: AccountId) -> Ustr {
    match configured {
        Some(code) if !code.contains('-') => Ustr::from(code),
        _ => Ustr::from(
            account_id
                .as_str()
                .rsplit_once('-')
                .map_or(account_id.as_str(), |(_, code)| code),
        ),
    }
}

// Rows of one IB refresh batch arrive within milliseconds of each other.
const ACCOUNT_SUMMARY_QUIET: Duration = Duration::from_secs(1);

// Ledger rows that change within this window of the first one go into one account state
const ACCOUNT_LEDGER_WINDOW: Duration = Duration::from_secs(1);

// Ceiling of the delay between reopens after a reopen is lost to another connection loss. It
// equals the ceiling of ibapi's transport reconnect delay, which the reopens followed in the
// library wrapper this loop replaces.
const ACCOUNT_SUMMARY_REOPEN_DELAY_MAX: Duration = Duration::from_secs(30);

const ACCOUNT_SUMMARY_TAGS: &[&str] = &[
    AccountSummaryTags::NET_LIQUIDATION,
    AccountSummaryTags::TOTAL_CASH_VALUE,
    AccountSummaryTags::SETTLED_CASH,
    AccountSummaryTags::BUYING_POWER,
    AccountSummaryTags::EQUITY_WITH_LOAN_VALUE,
    AccountSummaryTags::AVAILABLE_FUNDS,
    AccountSummaryTags::EXCESS_LIQUIDITY,
    AccountSummaryTags::INIT_MARGIN_REQ,
    AccountSummaryTags::MAINT_MARGIN_REQ,
    AccountSummaryTags::CUSHION,
];

pub type AccountSnapshot = (Vec<AccountBalance>, Vec<MarginBalance>, Option<Params>);

#[derive(Default)]
struct AccountSummaryAccumulator {
    balances: Vec<AccountSummaryBalance>,
    margins: Vec<MarginBalance>,
    info: IndexMap<String, serde_json::Value>,
}

// Amounts of one account's ledger in each currency
#[derive(Clone, Default)]
struct AccountLedger {
    cash: IndexMap<Currency, Decimal>,
    accrued_interest: IndexMap<Currency, Decimal>,
    accrued_dividends: IndexMap<Currency, Decimal>,
}

impl AccountLedger {
    // Returns `true` if the row changes an amount
    fn merge(&mut self, ib_account: Ustr, value: &AccountMultiValue) -> bool {
        // The `BASE` rows convert all currencies into the base currency
        if value.account != ib_account.as_str() || value.currency == "BASE" {
            return false;
        }

        let amounts = match value.base_key() {
            "CashBalance" => &mut self.cash,
            "AccruedCash" => &mut self.accrued_interest,
            "NetDividend" => &mut self.accrued_dividends,
            _ => return false,
        };
        let row = parse_currency(&value.currency)
            .and_then(|currency| Ok((currency, parse_balance_decimal(&value.value)?)));

        match row {
            Ok((currency, amount)) => amounts.insert(currency, amount) != Some(amount),
            Err(e) => {
                log::warn!("Failed to parse account ledger row {}: {e}", value.key);
                false
            }
        }
    }

    // Returns the interest and dividends each currency has accrued and not yet received as cash
    fn accrued(&self) -> IndexMap<Currency, Decimal> {
        let mut accrued = self.accrued_interest.clone();
        for (&currency, &amount) in &self.accrued_dividends {
            *accrued.entry(currency).or_default() += amount;
        }
        accrued.retain(|_, amount| !amount.is_zero());
        accrued
    }
}

// Marks a summary whose balance total is `NetLiquidation`, which holds every holding
fn equity_snapshot((balances, margins, info): AccountSnapshot) -> AccountSnapshot {
    let info = info.map(|info| {
        let mut info = (*info).clone();

        // Without the tag, the total is another amount of the summary
        if info.contains_key(AccountSummaryTags::NET_LIQUIDATION) {
            info.insert(BALANCES_ARE_EQUITY_INFO_KEY.to_string(), true.into());
        }
        Params::new(info)
    });
    (balances, margins, info)
}

// Returns `summary` with the cash of `ledger` as its balances
fn cash_snapshot(
    summary: &AccountSnapshot,
    ledger: &AccountLedger,
) -> anyhow::Result<AccountSnapshot> {
    let (summary_balances, margins, info) = summary;
    anyhow::ensure!(
        !ledger.cash.is_empty(),
        "IB account ledger has no cash balance"
    );

    let mut balances = ledger
        .cash
        .iter()
        .map(|(&currency, &cash)| {
            // The summary reports the account's base currency, where IB's available funds are
            // free to use whatever the cash is
            let free = summary_balances
                .iter()
                .find(|balance| balance.currency == currency)
                .map_or_else(
                    || cash.max(Decimal::ZERO),
                    |balance| balance.free.as_decimal(),
                );
            AccountBalance::from_total_and_free(cash, free, currency)
        })
        .collect::<Result<Vec<_>, _>>()?;
    balances.sort_by(|a, b| a.currency.code.as_str().cmp(b.currency.code.as_str()));

    let mut info: IndexMap<String, serde_json::Value> =
        info.as_deref().cloned().unwrap_or_default();
    info.insert(BALANCES_SNAPSHOT_COMPLETE_INFO_KEY.to_string(), true.into());
    info.insert(BALANCES_ARE_CASH_INFO_KEY.to_string(), true.into());

    let accrued = ledger.accrued();
    if !accrued.is_empty() {
        info.insert(
            BALANCES_ACCRUED_INFO_KEY.to_string(),
            accrued
                .iter()
                .map(|(currency, amount)| (currency.code.to_string(), amount.to_string().into()))
                .collect::<serde_json::Map<_, _>>()
                .into(),
        );
    }

    Ok((balances, margins.clone(), Some(Params::new(info))))
}

fn account_summary_group() -> AccountGroup {
    AccountGroup("All".to_string())
}

/// Subscribe to account summary and parse to balances and margins.
///
/// The returned `info` also carries one `reqAccountUpdates` snapshot, because IB serves
/// values such as `PostExpirationExcess` only on that stream and not as summary tags.
///
/// # Errors
///
/// Returns an error if the account summary subscription fails.
pub async fn subscribe_account_summary(
    client: &Arc<Client>,
    ib_account: Ustr,
    timeout: Duration,
) -> anyhow::Result<AccountSnapshot> {
    let deadline = tokio::time::Instant::now() + timeout;
    let group = account_summary_group();
    let request =
        client.account_summary_snapshots(&group, ACCOUNT_SUMMARY_TAGS, ACCOUNT_SUMMARY_QUIET);
    let mut snapshots = within_request_timeout(request, "account summary", timeout)
        .await?
        .context("Failed to subscribe to account summary")?;
    let first = tokio::time::timeout_at(deadline, snapshots.next()).await;
    // TWS counts the request until its cancel, so the cancel is written on every path, before
    // the caller can send another request
    snapshots.cancel().await;
    let snapshot = first
        .map_err(|_| request_timeout_error("account summary", timeout))?
        .context("IB account summary ended before its first snapshot")??;
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    account_snapshot(client, ib_account, &snapshot, remaining).await
}

/// Reads one account state, with the balances [`stream_account_state`] publishes.
///
/// # Errors
///
/// Returns an error if the account summary fails, or, without a `base_currency`, if the account
/// ledger fails or has no cash balance.
pub async fn subscribe_account_state(
    client: &Arc<Client>,
    ib_account: Ustr,
    base_currency: Option<Currency>,
    timeout: Duration,
) -> anyhow::Result<AccountSnapshot> {
    if base_currency.is_some() {
        return subscribe_account_summary(client, ib_account, timeout)
            .await
            .map(equity_snapshot);
    }

    // Both run to their end, so a failed ledger read does not drop the summary before its cancel
    let (summary, ledger) = tokio::join!(
        subscribe_account_summary(client, ib_account, timeout),
        read_account_ledger(client, ib_account, timeout),
    );
    cash_snapshot(&summary?, &ledger?)
}

/// Streams the account state: delivers the first one, then one per change.
///
/// Without a `base_currency`, the balances are the cash IB holds in each currency, so a state needs
/// both the account summary and the account ledger. With one, the states are those of
/// [`stream_account_summary`].
///
/// # Errors
///
/// Returns an error if a subscription fails, or if its first data does not arrive within
/// `timeout`, in which case the subscription stays open.
pub async fn stream_account_state<F>(
    client: &Arc<Client>,
    ib_account: Ustr,
    base_currency: Option<Currency>,
    timeout: Duration,
    session_tasks: &TaskGroup,
    on_snapshot: F,
) -> anyhow::Result<()>
where
    F: Fn(AccountSnapshot) + Send + 'static,
{
    if base_currency.is_some() {
        return stream_account_summary(
            client,
            ib_account,
            timeout,
            session_tasks,
            move |summary| {
                on_snapshot(equity_snapshot(summary));
            },
        )
        .await;
    }

    let summaries = Arc::new(Mutex::new(CashAccountState {
        summary: None,
        ledger: None,
        on_snapshot,
    }));
    let ledgers = Arc::clone(&summaries);

    let (summary, ledger) = tokio::join!(
        stream_account_summary(client, ib_account, timeout, session_tasks, move |summary| {
            let mut state = summaries.lock();
            state.summary = Some(summary);
            state.publish();
        },),
        stream_account_ledger(client, ib_account, timeout, session_tasks, move |ledger| {
            let mut state = ledgers.lock();
            state.ledger = ledger;
            state.publish();
        }),
    );
    summary.and(ledger)
}

// The latest summary and ledger, which together make an account state
struct CashAccountState<F> {
    summary: Option<AccountSnapshot>,
    ledger: Option<AccountLedger>,
    on_snapshot: F,
}

impl<F: Fn(AccountSnapshot)> CashAccountState<F> {
    fn publish(&self) {
        let (Some(summary), Some(ledger)) = (&self.summary, &self.ledger) else {
            return;
        };

        match cash_snapshot(summary, ledger) {
            Ok(snapshot) => (self.on_snapshot)(snapshot),
            Err(e) => log::warn!("Failed to build account snapshot: {e}"),
        }
    }
}

/// Subscribe to account summary, deliver the first snapshot, and keep the subscription open.
///
/// IB repeats the summary about every 3 minutes on a live `reqAccountSummary` subscription. A
/// session task delivers one further snapshot per changed refresh through `on_snapshot`, and
/// requests the summary again after a transport reconnect or notice 1101.
///
/// # Errors
///
/// Returns an error if the subscription fails or the first snapshot cannot be built, or if it
/// does not arrive within `timeout`, in which case the subscription stays open.
pub async fn stream_account_summary<F>(
    client: &Arc<Client>,
    ib_account: Ustr,
    timeout: Duration,
    session_tasks: &TaskGroup,
    on_snapshot: F,
) -> anyhow::Result<()>
where
    F: Fn(AccountSnapshot) + Send + 'static,
{
    let mut snapshots = subscribe_account_summary_snapshots(client)
        .await
        .context("Failed to subscribe to account summary")?;
    log::debug!("Subscribed to account summary for account: {ib_account}");

    // A read owns the rows it has already collected. Time out the caller's wait without
    // dropping that read so the session task can finish the same batch.
    let mut first = Box::pin(async move {
        let snapshot = loop {
            match snapshots.next().await {
                Some(Ok(snapshot)) => break Some(snapshot),
                Some(Err(e)) => log_account_summary_error(ib_account, &e),
                None => break None,
            }
        };
        (snapshots, snapshot)
    });
    let ready = match tokio::time::timeout(timeout, &mut first).await {
        Ok((snapshots, snapshot)) => {
            let snapshot =
                snapshot.context("IB account summary ended before its first snapshot")?;
            on_snapshot(account_snapshot(client, ib_account, &snapshot, timeout).await?);
            Some(snapshots)
        }
        Err(_) => None,
    };
    let timed_out = ready.is_none();

    let client = Arc::clone(client);
    let cancel = session_tasks.cancellation_token();

    let future = async move {
        tokio::select! {
            () = cancel.cancelled() => {}
            () = async {
                let (snapshots, first_snapshot) = match ready {
                    Some(snapshots) => (snapshots, None),
                    None => first.await,
                };
                forward_account_summary(&client, ib_account, timeout, snapshots, first_snapshot, on_snapshot).await;
            } => {}
        }
    };

    session_tasks
        .spawn(future)
        .context("Failed to register IB account summary task")?;
    anyhow::ensure!(
        !timed_out,
        request_timeout_error("account summary", timeout)
    );
    Ok(())
}

async fn forward_account_summary<F>(
    client: &Arc<Client>,
    ib_account: Ustr,
    timeout: Duration,
    mut snapshots: AccountSummaryStream,
    mut first_snapshot: Option<AccountSummarySnapshot>,
    on_snapshot: F,
) where
    F: Fn(AccountSnapshot),
{
    loop {
        let next = match first_snapshot.take() {
            Some(snapshot) => Some(Ok(snapshot)),
            None => snapshots.next().await,
        };
        let Some(next) = next else {
            break;
        };

        match next {
            Ok(snapshot) => match account_snapshot(client, ib_account, &snapshot, timeout).await {
                Ok(snapshot) => on_snapshot(snapshot),
                Err(e) => log::warn!("Failed to build account snapshot: {e}"),
            },
            Err(e) if is_notice_lag_refresh(&e, snapshots.is_open()) => {}
            Err(e) => log_account_summary_error(ib_account, &e),
        }
    }

    log::warn!("IB account summary stream ended for account: {ib_account}");
}

async fn subscribe_account_summary_snapshots(
    client: &Arc<Client>,
) -> Result<AccountSummaryStream, ibapi::Error> {
    let (notices, snapshots) = open_account_summary(client).await?;

    Ok(AccountSummaryStream {
        client: Arc::clone(client),
        notices,
        snapshots: Some(snapshots),
        cancelled: false,
        reopen_delays: None,
    })
}

// The notice stream opens first, so a 1101 that arrives after it exists is seen, including one
// that arrives before the request is written, which costs one extra refresh
async fn open_account_summary(
    client: &Client,
) -> Result<(NoticeStream, AccountSummarySnapshots), ibapi::Error> {
    let notices = client.notice_stream();
    let snapshots = client
        .account_summary_snapshots(
            &account_summary_group(),
            ACCOUNT_SUMMARY_TAGS,
            ACCOUNT_SUMMARY_QUIET,
        )
        .await?;

    Ok((notices, snapshots))
}

/// Account summary snapshots that survive transport reconnects and notice 1101.
///
/// After a connection loss, [`Self::next`] waits for the reconnect and requests the summary
/// again. On notice 1101, or a lag of the notice stream that may have dropped one, it cancels the
/// invalidated request and opens a replacement, and a notice 1102 leaves the request and its rows
/// alone. The first item after a reopen is the gap: `Gap::Reconnected`, the 1101 notice, or
/// `Gap::Lagged`. A `Gap::Lagged` item also ends the stream when the snapshot stream itself lags.
/// An unexpected end or transient request error reopens the subscription with backoff.
/// Explicit cancellation and permanent request errors end the stream.
struct AccountSummaryStream {
    client: Arc<Client>,
    notices: NoticeStream,
    // `None` once the stream has ended
    snapshots: Option<AccountSummarySnapshots>,
    cancelled: bool,
    reopen_delays: Option<(u64, u64)>,
}

impl AccountSummaryStream {
    fn is_open(&self) -> bool {
        self.snapshots.is_some()
    }

    // Not cancel-safe, like the library stream it reads
    async fn next(&mut self) -> Option<Result<AccountSummarySnapshot, ibapi::Error>> {
        let snapshots = self.snapshots.as_mut()?;
        let item = tokio::select! {
            biased;
            lost = data_lost(&mut self.notices) => Err(lost.into()),
            item = snapshots.next() => Ok(item),
        };

        match item {
            Err(gap) => {
                if let ibapi::Error::Gap(gap @ Gap::Lagged { .. }) = &gap {
                    log::info!(
                        "IB account summary notice stream fell behind ({gap}); requesting the summary again"
                    );
                }
                let invalidated = self.snapshots.take();
                Some(Err(self.reopen(gap, invalidated).await))
            }
            // The request died with its session, so the dropped stream sends no cancel
            Ok(Some(Err(e))) if e.is_connection_lost() => {
                self.snapshots = None;
                Some(Err(self
                    .reopen(ibapi::Error::Gap(Gap::Reconnected), None)
                    .await))
            }
            Ok(Some(Err(ibapi::Error::Cancelled))) => {
                self.cancelled = true;
                Some(Err(ibapi::Error::Cancelled))
            }
            Ok(None) if !self.cancelled => {
                let invalidated = self.snapshots.take();
                self.reopen_delays.get_or_insert((1, 2));
                Some(Err(self
                    .reopen(ibapi::Error::UnexpectedEndOfStream, invalidated)
                    .await))
            }
            Ok(Some(Err(e))) if !self.cancelled && account_summary_can_retry(&e) => {
                let invalidated = self.snapshots.take();
                self.reopen_delays.get_or_insert((1, 2));
                Some(Err(self.reopen(e, invalidated).await))
            }
            Ok(item @ (Some(Err(_)) | None)) => {
                self.snapshots = None;
                item
            }
            Ok(item) => {
                self.reopen_delays = None;
                item
            }
        }
    }

    // Returns `gap` once the replacement is open, or the error that ends the stream
    async fn reopen(
        &mut self,
        gap: ibapi::Error,
        mut invalidated: Option<AccountSummarySnapshots>,
    ) -> ibapi::Error {
        loop {
            if let Err(e) = self.client.wait_connected().await {
                return e;
            }

            if let Some(delay) = self.reopen_delays.as_mut().map(next_reopen_delay)
                && let Err(e) = wait_reopen_delay(&mut self.notices, delay).await
            {
                return e;
            }

            match self.refresh(invalidated.take()).await {
                Ok((notices, snapshots)) => {
                    self.notices = notices;
                    self.snapshots = Some(snapshots);
                    return gap;
                }
                Err(e) if e.is_connection_lost() || account_summary_can_retry(&e) => {
                    self.reopen_delays.get_or_insert((1, 2));
                }
                Err(e) => return e,
            }
        }
    }

    // Runs in a spawned task, so a cancel of the caller leaves the cancel and the request to
    // finish: the old request does not stay open at TWS and no write stops mid-frame. The delay
    // stays outside, because it only runs once `invalidated` has been taken.
    async fn refresh(
        &self,
        invalidated: Option<AccountSummarySnapshots>,
    ) -> Result<(NoticeStream, AccountSummarySnapshots), ibapi::Error> {
        let client = Arc::clone(&self.client);

        let task = get_runtime().spawn(async move {
            // TWS allows two account summary requests at a time
            if let Some(invalidated) = invalidated {
                invalidated.cancel().await;
            }
            open_account_summary(&client).await
        });

        match task.await {
            Ok(opened) => opened,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(_) => Err(ibapi::Error::Shutdown),
        }
    }
}

// The client closes its notice stream when it shuts down, which ends the delay
async fn wait_reopen_delay(
    notices: &mut NoticeStream,
    delay: Duration,
) -> Result<(), ibapi::Error> {
    let delay = tokio::time::sleep(delay);
    tokio::pin!(delay);

    loop {
        tokio::select! {
            () = &mut delay => return Ok(()),
            event = notices.next() => {
                if event.is_none() {
                    return Err(ibapi::Error::Shutdown);
                }
            }
        }
    }
}

fn account_summary_can_retry(error: &ibapi::Error) -> bool {
    match error {
        ibapi::Error::Notice(notice) => matches!(notice.code, 320 | 322 | 323),
        ibapi::Error::UnexpectedEndOfStream
        | ibapi::Error::ProtobufDecode(_)
        | ibapi::Error::Timeout => true,
        _ => false,
    }
}

// Fibonacci seconds, 1, 2, 3, 5, 8, up to the ceiling. `state` holds the delay and its successor.
fn next_reopen_delay(state: &mut (u64, u64)) -> Duration {
    let (delay, next) = *state;
    *state = (
        next,
        delay
            .saturating_add(next)
            .min(ACCOUNT_SUMMARY_REOPEN_DELAY_MAX.as_secs()),
    );

    Duration::from_secs(delay)
}

// A lag of the notice stream reopened the request, and `AccountSummaryStream::next` logged it. A
// lag of the snapshots ends the stream, which the caller reports.
fn is_notice_lag_refresh(e: &ibapi::Error, stream_open: bool) -> bool {
    stream_open && matches!(e, ibapi::Error::Gap(Gap::Lagged { .. }))
}

fn log_account_summary_error(ib_account: Ustr, e: &ibapi::Error) {
    match e {
        ibapi::Error::Gap(gap @ Gap::Reconnected) => {
            log::info!("IB account summary resubscribed for account {ib_account}: {gap}");
        }
        ibapi::Error::Notice(notice) if notice.code == CONNECTIVITY_RESTORED_DATA_LOST_CODE => {
            log::info!("IB account summary resubscribed for account {ib_account}: {notice}");
        }
        e => log::warn!("Error receiving account summary: {e}"),
    }
}

// Folds the rows of `ib_account` from a summary snapshot that covers every account
fn accumulate_account_summary(
    snapshot: &AccountSummarySnapshot,
    ib_account: Ustr,
) -> AccountSummaryAccumulator {
    let mut accumulator = AccountSummaryAccumulator::default();

    for summary in snapshot
        .iter()
        .filter(|summary| summary.account == ib_account.as_str())
    {
        // Record the raw summary tag so the account state carries the venue-reported values
        // (for example TotalCashValue) that do not map to the typed balances and margins.
        accumulator.info.insert(
            summary.tag.clone(),
            serde_json::Value::from(summary.value.as_str()),
        );

        if let Err(e) = merge_account_summary_balance(&mut accumulator.balances, summary) {
            log::warn!("Failed to parse account summary: {e}");
        }

        // IB reports INIT_MARGIN_REQ and MAINT_MARGIN_REQ as separate summary entries; merge
        // them into one `MarginBalance` per currency so neither half overwrites the other when
        // the account-wide margin store keys by `Currency`.
        merge_account_summary_margin(&mut accumulator.margins, summary);
    }

    accumulator
}

async fn account_snapshot(
    client: &Arc<Client>,
    ib_account: Ustr,
    snapshot: &AccountSummarySnapshot,
    timeout: Duration,
) -> anyhow::Result<AccountSnapshot> {
    let accumulator = accumulate_account_summary(snapshot, ib_account);
    let mut info = accumulator.info;

    if !timeout.is_zero()
        && let Err(e) =
            merge_account_updates_snapshot(client, ib_account.as_str(), &mut info, timeout).await
    {
        log::warn!("Failed to collect account updates: {e}");
    }

    let balances = finalize_account_summary_balances(accumulator.balances)?;
    let mut margins = accumulator.margins;
    margins.sort_by(|a, b| a.currency.code.as_str().cmp(b.currency.code.as_str()));

    log::debug!(
        "Received account summary: {} balances, {} margins",
        balances.len(),
        margins.len()
    );

    Ok((
        balances,
        margins,
        if info.is_empty() {
            None
        } else {
            Some(Params::new(info))
        },
    ))
}

// Drains one `reqAccountUpdates` snapshot into `info`, keyed by the raw IB key like the
// summary tags. Dropping the subscription sends the cancel, so no stream stays open
async fn merge_account_updates_snapshot(
    client: &Arc<Client>,
    raw_account_id: &str,
    info: &mut IndexMap<String, serde_json::Value>,
    timeout: Duration,
) -> anyhow::Result<()> {
    let account = IbAccountId(raw_account_id.to_string());
    let read = async {
        let mut subscription = client
            .account_updates(&account)
            .await
            .context("Failed to subscribe to account updates")?;
        let mut updates = IndexMap::new();

        while let Some(result) = subscription.next().await {
            match result? {
                SubscriptionItem::Data(AccountUpdate::AccountValue(value)) => {
                    merge_account_value(&mut updates, raw_account_id, &value);
                }
                SubscriptionItem::Data(AccountUpdate::End) => {
                    return Ok::<_, anyhow::Error>(updates);
                }
                SubscriptionItem::Data(
                    AccountUpdate::PortfolioValue(_) | AccountUpdate::UpdateTime(_),
                ) => {}
                SubscriptionItem::Notice(notice) => {
                    log::warn!("IB notice on account updates subscription: {notice}");
                }
                SubscriptionItem::Gap(gap) => return Err(ibapi::Error::Gap(gap).into()),
            }
        }
        Err(ibapi::Error::UnexpectedEndOfStream.into())
    };
    let updates = within_request_timeout(read, "account updates", timeout).await??;
    info.extend(updates);
    Ok(())
}

fn merge_account_value(
    info: &mut IndexMap<String, serde_json::Value>,
    raw_account_id: &str,
    value: &AccountValue,
) {
    if value
        .account
        .as_deref()
        .is_some_and(|account| account != raw_account_id)
    {
        return;
    }

    info.insert(
        value.key.clone(),
        serde_json::Value::from(value.value.as_str()),
    );
}

fn merge_account_summary_margin(margins: &mut Vec<MarginBalance>, summary: &AccountSummary) {
    let relevant = matches!(
        summary.tag.as_str(),
        AccountSummaryTags::INIT_MARGIN_REQ | AccountSummaryTags::MAINT_MARGIN_REQ
    );

    if !relevant {
        return;
    }

    let currency = match parse_currency(&summary.currency) {
        Ok(currency) => currency,
        Err(e) => {
            log::warn!("Skipping margin summary with unknown currency: {e}");
            return;
        }
    };

    let value = match parse_balance_decimal(&summary.value)
        .and_then(|d| Money::from_decimal(d, currency).map_err(|e| anyhow::anyhow!(e.to_string())))
    {
        Ok(money) => money,
        Err(e) => {
            log::warn!("Failed to parse margin value '{}': {}", summary.value, e);
            return;
        }
    };

    let existing = margins
        .iter_mut()
        .find(|m| m.currency == currency && m.instrument_id.is_none());

    match summary.tag.as_str() {
        AccountSummaryTags::INIT_MARGIN_REQ => match existing {
            Some(margin) => margin.initial = value,
            None => margins.push(MarginBalance::new(value, Money::zero(currency), None)),
        },
        AccountSummaryTags::MAINT_MARGIN_REQ => match existing {
            Some(margin) => margin.maintenance = value,
            None => margins.push(MarginBalance::new(Money::zero(currency), value, None)),
        },
        _ => unreachable!("relevant account summary tag was checked above"),
    }
}

#[derive(Clone)]
struct AccountSummaryBalance {
    currency: Currency,
    net_liquidation: Option<Decimal>,
    settled_cash: Option<Decimal>,
    total_cash_value: Option<Decimal>,
    available_funds: Option<Decimal>,
    buying_power: Option<Decimal>,
}

impl AccountSummaryBalance {
    fn new(currency: Currency) -> Self {
        Self {
            currency,
            net_liquidation: None,
            settled_cash: None,
            total_cash_value: None,
            available_funds: None,
            buying_power: None,
        }
    }

    fn into_balance(self) -> anyhow::Result<Option<AccountBalance>> {
        let Some(total) = self
            .net_liquidation
            .or(self.settled_cash)
            .or(self.total_cash_value)
            .or(self.available_funds)
            .or(self.buying_power)
        else {
            return Ok(None);
        };

        let free = self
            .available_funds
            .or(self.buying_power)
            .or(self.settled_cash)
            .or(self.total_cash_value)
            .unwrap_or(total);

        Ok(Some(AccountBalance::from_total_and_free(
            total,
            free,
            self.currency,
        )?))
    }
}

fn merge_account_summary_balance(
    balances: &mut Vec<AccountSummaryBalance>,
    summary: &AccountSummary,
) -> anyhow::Result<()> {
    let relevant = matches!(
        summary.tag.as_str(),
        AccountSummaryTags::NET_LIQUIDATION
            | AccountSummaryTags::SETTLED_CASH
            | AccountSummaryTags::TOTAL_CASH_VALUE
            | AccountSummaryTags::AVAILABLE_FUNDS
            | AccountSummaryTags::BUYING_POWER
    );

    if !relevant {
        return Ok(());
    }

    let currency = parse_currency(&summary.currency)?;
    let value = parse_balance_decimal(&summary.value)?;

    let balance = match balances.iter_mut().find(|b| b.currency == currency) {
        Some(balance) => balance,
        None => {
            balances.push(AccountSummaryBalance::new(currency));
            balances.last_mut().expect("balance was just inserted")
        }
    };

    match summary.tag.as_str() {
        AccountSummaryTags::NET_LIQUIDATION => balance.net_liquidation = Some(value),
        AccountSummaryTags::SETTLED_CASH => balance.settled_cash = Some(value),
        AccountSummaryTags::TOTAL_CASH_VALUE => balance.total_cash_value = Some(value),
        AccountSummaryTags::AVAILABLE_FUNDS => balance.available_funds = Some(value),
        AccountSummaryTags::BUYING_POWER => balance.buying_power = Some(value),
        _ => unreachable!("relevant account summary tag was checked above"),
    }

    Ok(())
}

fn finalize_account_summary_balances(
    summaries: Vec<AccountSummaryBalance>,
) -> anyhow::Result<Vec<AccountBalance>> {
    let mut balances = summaries
        .into_iter()
        .map(AccountSummaryBalance::into_balance)
        .collect::<anyhow::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    balances.sort_by(|a, b| a.currency.code.as_str().cmp(b.currency.code.as_str()));
    Ok(balances)
}

// Reads the account ledger up to IB's end marker. Dropping the subscription sends the cancel
async fn read_account_ledger(
    client: &Arc<Client>,
    ib_account: Ustr,
    timeout: Duration,
) -> anyhow::Result<AccountLedger> {
    let account = IbAccountId(ib_account.to_string());
    let read = async {
        let mut subscription = client
            .account_updates_multi(LedgerOnly::Yes)
            .account(&account)
            .subscribe()
            .await
            .context("Failed to subscribe to the account ledger")?;
        let mut ledger = AccountLedger::default();

        while let Some(result) = subscription.next().await {
            match result? {
                SubscriptionItem::Data(AccountUpdateMulti::AccountMultiValue(value)) => {
                    ledger.merge(ib_account, &value);
                }
                SubscriptionItem::Data(AccountUpdateMulti::End) => {
                    return Ok::<_, anyhow::Error>(ledger);
                }
                SubscriptionItem::Notice(notice) => {
                    log::warn!("IB notice on the account ledger: {notice}");
                }
                SubscriptionItem::Gap(gap) => return Err(ibapi::Error::Gap(gap).into()),
            }
        }
        Err(ibapi::Error::UnexpectedEndOfStream.into())
    };
    within_request_timeout(read, "account ledger", timeout).await?
}

// Delivers the ledger once it is complete and after each change, and `None` once it is no longer
// current. Returns when the first one arrives. After `timeout` it returns an error and leaves the
// stream open
async fn stream_account_ledger<F>(
    client: &Arc<Client>,
    ib_account: Ustr,
    timeout: Duration,
    session_tasks: &TaskGroup,
    on_ledger: F,
) -> anyhow::Result<()>
where
    F: Fn(Option<AccountLedger>) + Send + 'static,
{
    let (first_tx, first_rx) = tokio::sync::oneshot::channel();
    let client = Arc::clone(client);
    let cancel = session_tasks.cancellation_token();

    let future = async move {
        tokio::select! {
            () = cancel.cancelled() => {}
            () = forward_account_ledger(&client, ib_account, timeout, first_tx, on_ledger) => {}
        }
    };
    session_tasks
        .spawn(future)
        .context("Failed to register IB account ledger task")?;

    tokio::time::timeout(timeout, first_rx)
        .await
        .map_err(|_| request_timeout_error("account ledger", timeout))?
        .context("IB account ledger ended before its end marker")
}

// Reads the ledger request, which `resubscribing` sends again after a reconnect or a 1101. A
// request that ends is sent again after the delay of the account summary. One that fell behind, as
// rows may be lost, and one sent again which IB does not end within `timeout` are sent at once
async fn forward_account_ledger<F>(
    client: &Client,
    ib_account: Ustr,
    timeout: Duration,
    first: tokio::sync::oneshot::Sender<()>,
    on_ledger: F,
) where
    F: Fn(Option<AccountLedger>),
{
    let account = IbAccountId(ib_account.to_string());
    // Ends the delay before a new request when the client shuts down
    let mut notices = client.notice_stream();
    let mut reopen_delays = (1, 2);
    let mut first = Some(first);

    loop {
        let opened = Mutex::new(None);
        let mut items = resubscribing(client, &opened, || {
            client
                .account_updates_multi(LedgerOnly::Yes)
                .account(&account)
                .subscribe()
        });
        let mut ledger = AccountLedger::default();
        let mut complete = false;
        let mut publish_at = None;
        // When a request sent again must have ended. The caller bounds the wait for the first one
        let request_deadline = || tokio::time::Instant::now() + timeout;
        let mut end_by = first.is_none().then(request_deadline);

        let at_once = loop {
            // A ledger is published only when complete, and only an incomplete one has an end due
            let next = match publish_at.or(end_by) {
                Some(deadline) => tokio::time::timeout_at(deadline, items.next()).await,
                None => Ok(items.next().await),
            };
            let Ok(item) = next else {
                if !complete {
                    log::warn!(
                        "IB did not end the account ledger request within {timeout:?}; requesting it again"
                    );
                    break true;
                }
                on_ledger(Some(ledger.clone()));
                publish_at = None;
                continue;
            };
            let Some(item) = item else {
                log::warn!("IB account ledger stream ended for account: {ib_account}");
                break false;
            };

            match item {
                Ok(SubscriptionItem::Data(AccountUpdateMulti::AccountMultiValue(value))) => {
                    if ledger.merge(ib_account, &value) && complete {
                        publish_at.get_or_insert_with(|| {
                            tokio::time::Instant::now() + ACCOUNT_LEDGER_WINDOW
                        });
                    }
                }
                Ok(SubscriptionItem::Data(AccountUpdateMulti::End)) => {
                    complete = true;
                    publish_at = None;
                    end_by = None;
                    reopen_delays = (1, 2);
                    on_ledger(Some(ledger.clone()));

                    if let Some(first) = first.take() {
                        // The caller may have stopped waiting
                        let _ = first.send(());
                    }
                }
                // The request opened again sends the whole ledger, without the currencies now gone
                Ok(SubscriptionItem::Gap(Gap::Reconnected)) => {
                    ledger = AccountLedger::default();
                    complete = false;
                    publish_at = None;
                    end_by = Some(request_deadline());
                    on_ledger(None);
                }
                Ok(SubscriptionItem::Notice(notice))
                    if notice.code == CONNECTIVITY_RESTORED_DATA_LOST_CODE =>
                {
                    ledger = AccountLedger::default();
                    complete = false;
                    publish_at = None;
                    end_by = Some(request_deadline());
                    on_ledger(None);
                }
                Ok(SubscriptionItem::Gap(gap @ Gap::Lagged { .. })) => {
                    log::info!("IB account ledger fell behind ({gap}); requesting it again");
                    break true;
                }
                Ok(SubscriptionItem::Notice(notice)) => {
                    log::warn!("IB notice on the account ledger: {notice}");
                }
                Ok(SubscriptionItem::Gap(gap)) => {
                    log::debug!("IB gap on the account ledger: {gap}");
                }
                Err(e) => {
                    log::warn!("Error receiving the account ledger: {e}");
                    break false;
                }
            }
        };

        on_ledger(None);
        // TWS keeps a request open while a clone of its subscription lives
        let replaced = opened.lock().take();
        if let Some(subscription) = replaced {
            cancel_recovery_subscription(subscription).await;
        }
        drop(items);

        if client.wait_connected().await.is_err() {
            break;
        }

        if !at_once {
            let delay = next_reopen_delay(&mut reopen_delays);

            if wait_reopen_delay(&mut notices, delay).await.is_err() {
                break;
            }
        }
    }
}

/// Subscribe to PnL updates for the account.
///
/// This spawns a background task to handle PnL updates.
///
/// # Errors
///
/// Returns an error if subscription fails.
pub async fn subscribe_pnl(
    client: &Arc<Client>,
    ib_account: Ustr,
    session_tasks: &TaskGroup,
) -> anyhow::Result<()> {
    let account = IbAccountId(ib_account.to_string());
    // Only checks that the request is accepted. The stream below opens its own request once its
    // notice stream exists, so a 1101 cannot void the request it holds before it can see it
    let subscription = client
        .pnl(&account)
        .subscribe()
        .await
        .context("Failed to subscribe to PnL")?;
    subscription.cancel().await;

    log::debug!("Subscribed to PnL updates for account: {ib_account}");

    // The PnL request is sent again after a transport reconnect or a 1101, as a TWS restart
    // ends the subscription. OBSERVED, paper TWS 2026-11-30: a PnL stream can send an all-zero
    // first frame, also on a fresh request (2 of 18 at connect), so a reopen can publish a zero PnL
    // first
    let client = Arc::clone(client);
    let future = async move {
        let opened = parking_lot::Mutex::new(None);
        let items = resubscribing(&client, &opened, || client.pnl(&account).subscribe());
        let mut items = std::pin::pin!(items);

        while let Some(result) = items.next().await {
            match result {
                Ok(SubscriptionItem::Data(pnl)) => {
                    log::debug!(
                        "PnL update - Daily: {:?}, Unrealized: {:?}, Realized: {:?}",
                        pnl.daily_pnl,
                        pnl.unrealized_pnl,
                        pnl.realized_pnl
                    );
                    // Note: Account state updates are handled by position updates and account summary
                    // PnL is informational and tracked separately. If needed, account state can be
                    // generated by subscribing to account summary which includes updated balances.
                }
                Ok(SubscriptionItem::Notice(notice)) => {
                    log::debug!("IB notice on PnL updates: {notice}");
                }
                Ok(SubscriptionItem::Gap(gap)) => {
                    log::debug!("IB gap on PnL updates: {gap}");
                }
                Err(e) => {
                    log::warn!("Error receiving PnL update: {e}");
                }
            }
        }
    };

    session_tasks
        .spawn(future)
        .context("Failed to register IB PnL task")?;

    Ok(())
}

/// Returns the contracts of the account's open positions, so their instruments can be
/// published before reconciliation.
///
/// # Errors
///
/// Returns an error if the position request fails, or ends without IB's end marker.
pub async fn open_position_contracts(
    client: &Arc<Client>,
    ib_account: Ustr,
    timeout: Duration,
) -> anyhow::Result<Vec<Contract>> {
    let subscription = client
        .positions()
        .await
        .context("Failed to request positions")?;
    let mut subscription = subscription.filter_data();
    let mut contracts = Vec::new();

    let read = async {
        while let Some(result) = subscription.next().await {
            match result.map_err(positions_read_error)? {
                ibapi::accounts::PositionUpdate::Position(position) => {
                    if position.account == ib_account.as_str() && position.position != 0.0 {
                        contracts.push(position.contract);
                    }
                }
                ibapi::accounts::PositionUpdate::End => return Ok(()),
            }
        }
        Err(positions_unended_error())
    };
    within_request_timeout(read, "positions", timeout).await??;

    log::debug!(
        "Found {} open positions for account {}",
        contracts.len(),
        ib_account
    );

    Ok(contracts)
}

// TWS can leave a request unanswered, such as an open orders request during an internet outage,
// which it holds until the restore
pub(super) async fn within_request_timeout<T>(
    read: impl Future<Output = T>,
    request: &str,
    timeout: Duration,
) -> anyhow::Result<T> {
    tokio::time::timeout(timeout, read)
        .await
        .map_err(|_| request_timeout_error(request, timeout))
}

pub(super) fn request_timeout_error(request: &str, timeout: Duration) -> anyhow::Error {
    anyhow::anyhow!("IB did not end the {request} request within {timeout:?}")
}

// TWS answers a positions request sent during an internet outage with a 2151 of no request and
// sends nothing more for it, which ibapi turns into an error that ends the subscription
pub(super) fn positions_read_error(e: ibapi::Error) -> anyhow::Error {
    match e {
        ibapi::Error::Notice(notice)
            if notice.code == ibapi::notices::POSITIONS_UNAVAILABLE_CODE =>
        {
            anyhow::anyhow!(
                "IB positions are unavailable: TWS answered the positions request with {notice}"
            )
        }
        e => anyhow::Error::from(e).context("Failed to read positions"),
    }
}

pub(super) fn positions_unended_error() -> anyhow::Error {
    anyhow::Error::from(ibapi::Error::UnexpectedEndOfStream)
        .context("IB ended the positions request before its end marker")
}

fn parse_balance_decimal(value: &str) -> anyhow::Result<Decimal> {
    value
        .parse::<Decimal>()
        .context(format!("Failed to parse balance value: {value}"))
}

fn parse_currency(currency: &str) -> anyhow::Result<Currency> {
    anyhow::ensure!(!currency.is_empty(), "Account summary currency was empty");
    if let Some(currency) = Currency::try_from_str(currency) {
        return Ok(currency);
    }

    // IB holds cash in currencies the registry does not list, such as AED
    let unlisted = Currency::new_checked(currency, 2, 0, currency, CurrencyType::Fiat)?;
    Currency::register(unlisted, false)?;
    Ok(unlisted)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ibapi::{
        Client, RateLimiter,
        accounts::{AccountMultiValue, AccountSummary, AccountSummarySnapshot, AccountValue},
        notices::NoticeEvent,
        subscriptions::Gap,
    };
    use indexmap::IndexMap;
    use nautilus_core::Params;
    use nautilus_live::task::TaskGroup;
    use nautilus_model::{
        enums::CurrencyType,
        events::account::state::{
            BALANCES_ACCRUED_INFO_KEY, BALANCES_ARE_CASH_INFO_KEY, BALANCES_ARE_EQUITY_INFO_KEY,
            BALANCES_SNAPSHOT_COMPLETE_INFO_KEY,
        },
        identifiers::AccountId,
        types::{AccountBalance, Currency, MarginBalance, Money},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use ustr::Ustr;

    use super::{
        AccountLedger, AccountSnapshot, AccountSummaryStream, AccountSummaryTags,
        accumulate_account_summary, cash_snapshot, equity_snapshot,
        finalize_account_summary_balances, forward_account_ledger, ib_account_code,
        is_notice_lag_refresh, merge_account_summary_balance, merge_account_summary_margin,
        merge_account_updates_snapshot, merge_account_value, next_reopen_delay,
        open_position_contracts, parse_currency, stream_account_ledger, stream_account_state,
        stream_account_summary, subscribe_account_state, subscribe_account_summary_snapshots,
        subscribe_pnl, wait_reopen_delay,
    };
    use crate::stubs::{
        accept_fake_tws, account_ledger_frames, account_ledger_row, error_frame, frame_message_id,
        proto_bytes_field, proto_frame, proto_varint_field, proto_varint_value, read_ib_frame,
        serve_unanswering_venue,
    };

    // Reads that TWS never ends fail at the request timeout instead of holding connect: the
    // positions read TWS does not answer at all, and the account updates read and the first
    // account summary, which an outage's global 2151 does not end
    #[rstest]
    #[case::positions("positions", None)]
    #[case::account_updates("account updates", Some(2151))]
    #[case::account_summary("account summary", Some(2151))]
    #[tokio::test]
    async fn test_reads_tws_never_ends_fail_at_timeout(
        #[case] read: &str,
        #[case] notice_code: Option<i32>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let notice =
            notice_code.map(|code| error_frame(-1, code, "Positions info is not available yet."));

        let server = tokio::spawn(serve_unanswering_venue(listener, done_rx, notice));
        let timeout = std::time::Duration::from_millis(300);

        let error = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let error = match read {
                "positions" => open_position_contracts(&client, Ustr::from("DU123"), timeout)
                    .await
                    .map(|_| ())
                    .unwrap_err(),
                "account updates" => {
                    let mut info = IndexMap::new();
                    merge_account_updates_snapshot(&client, "DU123", &mut info, timeout)
                        .await
                        .unwrap_err()
                }
                _ => {
                    let tasks = TaskGroup::new();
                    stream_account_summary(&client, Ustr::from("DU123"), timeout, &tasks, |_| {})
                        .await
                        .unwrap_err()
                }
            };
            client.disconnect().await;
            done_tx.send(()).unwrap();
            server.await.unwrap();
            error
        })
        .await
        .expect("the read must end at its timeout");

        assert_eq!(
            error.to_string(),
            format!("IB did not end the {read} request within {timeout:?}")
        );
    }

    // A dump TWS never ends does not refuse the next ones: each later dump subscribes again and
    // fails at its own timeout
    #[rstest]
    #[tokio::test]
    async fn test_account_updates_dumps_after_an_abandoned_dump_fail_at_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_unanswering_venue(listener, done_rx, None));
        let timeout = std::time::Duration::from_millis(300);

        let results = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let mut info = IndexMap::new();
            let mut results = Vec::new();

            for _ in 0..3 {
                let result = merge_account_updates_snapshot(&client, "DU123", &mut info, timeout)
                    .await
                    .map_err(|e| e.to_string());
                results.push(result);
            }
            client.disconnect().await;
            done_tx.send(()).unwrap();
            server.await.unwrap();
            results
        })
        .await
        .expect("the dumps must end");

        let expected = Err(format!(
            "IB did not end the account updates request within {timeout:?}"
        ));
        assert_eq!(results, vec![expected.clone(), expected.clone(), expected]);
    }

    // TWS answers a positions request sent during an internet outage with a 2151 of no request
    // and nothing more, which fails the read at once instead of returning no positions
    #[rstest]
    #[tokio::test]
    async fn test_position_contracts_fail_when_positions_are_unavailable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let notice = error_frame(-1, 2151, "Positions info is not available yet.");
        let server = tokio::spawn(serve_unanswering_venue(listener, done_rx, Some(notice)));

        let error = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let error = open_position_contracts(
                &client,
                Ustr::from("DU123"),
                std::time::Duration::from_secs(5),
            )
            .await
            .unwrap_err();
            client.disconnect().await;
            done_tx.send(()).unwrap();
            server.await.unwrap();
            error
        })
        .await
        .expect("the read must fail before its timeout");

        assert_eq!(
            error.to_string(),
            "IB positions are unavailable: TWS answered the positions request with [2151] Positions info is not available yet."
        );
    }

    // The PnL stream outlives a TWS restart: after the transport reconnects, the PnL request is
    // sent again
    #[rstest]
    #[tokio::test]
    async fn test_pnl_is_requested_again_after_reconnect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            let pnl_request = frame_message_id(&request);
            drop(socket);

            let mut socket = accept_fake_tws(&listener).await;
            loop {
                let frame = read_ib_frame(&mut socket).await.unwrap();
                if frame_message_id(&frame) == pnl_request {
                    return (listener, socket);
                }
            }
        });

        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let tasks = TaskGroup::new();
        super::subscribe_pnl(&client, Ustr::from("DU123"), &tasks)
            .await
            .unwrap();
        let resubscribed = tokio::time::timeout(std::time::Duration::from_secs(20), server).await;
        tasks.cancellation_token().cancel();
        client.disconnect().await;

        assert!(
            resubscribed.is_ok(),
            "the PnL request must be sent again after the reconnect"
        );
    }

    fn account_summary_row(request_id: i32, tag: &str, value: &str) -> Vec<u8> {
        let mut row = Vec::new();
        proto_varint_field(&mut row, 1, request_id as u64);
        proto_bytes_field(&mut row, 2, b"DU123");
        proto_bytes_field(&mut row, 3, tag.as_bytes());
        proto_bytes_field(&mut row, 4, value.as_bytes());
        proto_bytes_field(&mut row, 5, b"USD");
        proto_frame(263, &row)
    }

    fn account_summary_end(request_id: i32) -> Vec<u8> {
        let mut end = Vec::new();
        proto_varint_field(&mut end, 1, request_id as u64);
        proto_frame(264, &end)
    }

    // A startup deadline lands between two rows of the first summary. The caller times out,
    // and the background task must deliver one snapshot with both rows after the end marker.
    #[tokio::test]
    async fn test_account_summary_timeout_keeps_the_in_flight_batch() {
        use std::time::Duration;

        use futures_util::poll;
        use nautilus_live::task::TaskGroup;
        use tokio::{
            io::AsyncWriteExt,
            sync::{mpsc, oneshot},
            time,
        };

        const ROW_SENT_NOTICE: i32 = 2104;
        let request_timeout = Duration::from_millis(500);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (continue_tx, continue_rx) = oneshot::channel();
        let (canceled_tx, canceled_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), 262);
            let request_id = proto_varint_value(&request[5..]);
            socket
                .write_all(&account_summary_row(request_id, "NetLiquidation", "100.00"))
                .await
                .unwrap();
            socket
                .write_all(&error_frame(
                    -1,
                    ROW_SENT_NOTICE,
                    "Test first account row delivered",
                ))
                .await
                .unwrap();
            continue_rx.await.unwrap();
            socket
                .write_all(&account_summary_row(request_id, "AvailableFunds", "60.00"))
                .await
                .unwrap();
            socket
                .write_all(&account_summary_end(request_id))
                .await
                .unwrap();
            let mut requests = Vec::new();
            let mut canceled = Some(canceled_tx);
            while let Some(frame) = read_ib_frame(&mut socket).await {
                let id = frame_message_id(&frame);
                requests.push(id);
                if id == 206 && frame.get(5) == Some(&1) {
                    socket.write_all(&proto_frame(254, &[])).await.unwrap();
                }

                if id == 63
                    && let Some(canceled) = canceled.take()
                {
                    canceled.send(()).unwrap();
                }
            }
            requests
        });

        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let tasks = TaskGroup::new();
        let (snapshot_tx, mut snapshots) = mpsc::unbounded_channel();
        let mut notices = client.notice_stream();
        let mut startup = std::pin::pin!(stream_account_summary(
            &client,
            Ustr::from("DU123"),
            request_timeout,
            &tasks,
            move |snapshot| snapshot_tx.send(snapshot).unwrap(),
        ));

        time::pause();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut row_dispatched = std::pin::pin!(async {
            while let Some(event) = notices.next().await {
                if let NoticeEvent::Notice(notice) = event
                    && notice.code == ROW_SENT_NOTICE
                    && notice.message == "Test first account row delivered"
                {
                    return;
                }
            }
            panic!("notice stream ended before the first row was dispatched");
        });

        loop {
            assert!(poll!(&mut startup).is_pending());
            if poll!(&mut row_dispatched).is_ready() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fake TWS did not dispatch the first row"
            );
            tokio::task::yield_now().await;
        }
        // Poll again after the notice confirms the earlier row has been dispatched.
        assert!(poll!(&mut startup).is_pending());
        time::advance(request_timeout).await;
        let error = startup.await.unwrap_err();
        time::resume();
        assert_eq!(
            error.to_string(),
            "IB did not end the account summary request within 500ms"
        );
        assert!(snapshots.try_recv().is_err());
        continue_tx.send(()).unwrap();

        let (balances, margins, info) = time::timeout(Duration::from_secs(5), snapshots.recv())
            .await
            .unwrap()
            .unwrap();
        tasks.begin_shutdown();
        tasks
            .finish_shutdown(Duration::from_secs(5), Duration::from_secs(1))
            .await
            .unwrap();
        time::timeout(Duration::from_secs(5), canceled_rx)
            .await
            .unwrap()
            .unwrap();
        client.disconnect().await;
        let requests = server.await.unwrap();
        assert_eq!(requests.iter().filter(|&&id| id == 262).count(), 0);
        assert_eq!(
            balances,
            vec![AccountBalance::new(
                Money::from("100 USD"),
                Money::from("40 USD"),
                Money::from("60 USD")
            )]
        );
        assert!(margins.is_empty());
        let info = info.unwrap();
        assert_eq!(info.get_str("NetLiquidation"), Some("100.00"));
        assert_eq!(info.get_str("AvailableFunds"), Some("60.00"));
        assert!(snapshots.try_recv().is_err());
    }

    // Only a lag that left the stream open was a notice lag that reopened the request
    #[rstest]
    #[case::notice_lag(ibapi::Error::Gap(Gap::Lagged { skipped: 3 }), true, true)]
    #[case::snapshot_lag(ibapi::Error::Gap(Gap::Lagged { skipped: 3 }), false, false)]
    #[case::reconnected(ibapi::Error::Gap(Gap::Reconnected), true, false)]
    #[case::cancelled(ibapi::Error::Cancelled, true, false)]
    fn test_notice_lag_refresh_is_not_logged_as_an_error(
        #[case] error: ibapi::Error,
        #[case] stream_open: bool,
        #[case] expected: bool,
    ) {
        assert_eq!(is_notice_lag_refresh(&error, stream_open), expected);
    }

    // Answers the account summary request, sends 1101, and answers the request the client
    // sends again. Returns the message IDs of the requests after the first
    async fn serve_account_summary_data_lost(
        listener: tokio::net::TcpListener,
        first_consumed: tokio::sync::oneshot::Receiver<()>,
        done: tokio::sync::oneshot::Receiver<()>,
    ) -> Vec<i32> {
        use tokio::io::AsyncWriteExt;

        let mut socket = accept_fake_tws(&listener).await;
        let request = read_ib_frame(&mut socket).await.unwrap();
        assert_eq!(frame_message_id(&request), 262);
        let request_id = proto_varint_value(&request[5..]);

        for frame in [
            account_summary_row(request_id, "NetLiquidation", "100.00"),
            account_summary_end(request_id),
        ] {
            socket.write_all(&frame).await.unwrap();
        }
        first_consumed.await.unwrap();
        socket
            .write_all(&error_frame(
                -1,
                1101,
                "Connectivity between IB and TWS has been restored- data lost.",
            ))
            .await
            .unwrap();

        let mut later = Vec::new();
        let request = loop {
            let frame = read_ib_frame(&mut socket).await.unwrap();
            later.push(frame_message_id(&frame));
            if frame_message_id(&frame) == 262 {
                break frame;
            }
        };
        let request_id = proto_varint_value(&request[5..]);

        for frame in [
            account_summary_row(request_id, "NetLiquidation", "200.00"),
            account_summary_end(request_id),
        ] {
            socket.write_all(&frame).await.unwrap();
        }

        let mut done = done;

        loop {
            tokio::select! {
                _ = &mut done => return later,
                frame = read_ib_frame(&mut socket) => match frame {
                    Some(frame) => later.push(frame_message_id(&frame)),
                    None => {
                        let _ = done.await;
                        return later;
                    }
                },
            }
        }
    }

    // TWS drops account data requests when it reports 1101, so the account summary is cancelled
    // and requested again, and its snapshots continue
    #[tokio::test]
    async fn test_account_summary_requests_again_after_data_lost() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let (first_consumed_tx, first_consumed_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(serve_account_summary_data_lost(
            listener,
            first_consumed_rx,
            done_rx,
        ));
        let client = std::sync::Arc::new(
            ibapi::Client::connect(&address.to_string(), 7)
                .await
                .unwrap(),
        );
        let mut snapshots = subscribe_account_summary_snapshots(&client).await.unwrap();
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), snapshots.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            first
                .iter()
                .map(|row| row.value.as_str())
                .collect::<Vec<_>>(),
            ["100.00"]
        );
        first_consumed_tx.send(()).unwrap();
        let gap = tokio::time::timeout(std::time::Duration::from_secs(10), snapshots.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(matches!(gap, ibapi::Error::Notice(notice) if notice.code == 1101));
        let next = tokio::time::timeout(std::time::Duration::from_secs(10), snapshots.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            next.iter()
                .map(|row| row.value.as_str())
                .collect::<Vec<_>>(),
            ["200.00"]
        );
        done_tx.send(()).unwrap();
        let later_requests = server.await.unwrap();
        client.disconnect().await;

        assert_eq!(later_requests, vec![63, 262]);
    }

    // ibapi's plain snapshot stream reports a dropped link as an error that `is_connection_lost`
    // accepts, not as the end of the stream, so a loop around it can wait for the reconnect
    #[tokio::test]
    async fn test_account_summary_snapshots_yield_connection_lost_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), 262);
            drop(socket);
            listener
        });
        let client = Client::connect(&address.to_string(), 7).await.unwrap();
        let mut snapshots = client
            .account_summary_snapshots(
                &super::account_summary_group(),
                super::ACCOUNT_SUMMARY_TAGS,
                super::ACCOUNT_SUMMARY_QUIET,
            )
            .await
            .unwrap();

        let item = tokio::time::timeout(std::time::Duration::from_secs(10), snapshots.next())
            .await
            .unwrap();
        let _listener = server.await.unwrap();
        client.disconnect().await;

        let error = item.unwrap().unwrap_err();
        assert!(error.is_connection_lost(), "{error:?}");
        assert!(matches!(error, ibapi::Error::ConnectionReset), "{error:?}");
    }

    // Reads requests up to the next account summary request and returns its ID with the message
    // IDs of the requests before it
    async fn read_account_summary_request(socket: &mut tokio::net::TcpStream) -> (i32, Vec<i32>) {
        let mut before = Vec::new();

        loop {
            let frame = read_ib_frame(socket).await.unwrap();

            if frame_message_id(&frame) == 262 {
                return (proto_varint_value(&frame[5..]), before);
            }
            before.push(frame_message_id(&frame));
        }
    }

    async fn send_account_summary(
        socket: &mut tokio::net::TcpStream,
        request_id: i32,
        rows: &[(&str, &str)],
    ) {
        use tokio::io::AsyncWriteExt;

        for (tag, value) in rows {
            socket
                .write_all(&account_summary_row(request_id, tag, value))
                .await
                .unwrap();
        }
        socket
            .write_all(&account_summary_end(request_id))
            .await
            .unwrap();
    }

    // Reads frames until the client closes the socket and returns their message IDs
    async fn read_message_ids(socket: &mut tokio::net::TcpStream) -> Vec<i32> {
        let mut ids = Vec::new();

        while let Some(frame) = read_ib_frame(socket).await {
            ids.push(frame_message_id(&frame));
        }
        ids
    }

    fn snapshot_rows(snapshot: &AccountSummarySnapshot) -> Vec<(&str, &str)> {
        snapshot
            .iter()
            .map(|row| (row.tag.as_str(), row.value.as_str()))
            .collect()
    }

    async fn next_item(
        stream: &mut AccountSummaryStream,
    ) -> Option<Result<AccountSummarySnapshot, ibapi::Error>> {
        tokio::time::timeout(std::time::Duration::from_secs(10), stream.next())
            .await
            .unwrap()
    }

    async fn connect_summary_stream(
        address: std::net::SocketAddr,
    ) -> (Arc<Client>, AccountSummaryStream) {
        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let stream = subscribe_account_summary_snapshots(&client).await.unwrap();
        (client, stream)
    }

    #[tokio::test]
    async fn test_account_summary_stream_yields_snapshot() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let (request_id, _) = read_account_summary_request(&mut socket).await;
            send_account_summary(
                &mut socket,
                request_id,
                &[("AvailableFunds", "60.00"), ("NetLiquidation", "100.00")],
            )
            .await;
            let _ = done_rx.await;
        });
        let (client, mut stream) = connect_summary_stream(address).await;

        let item = next_item(&mut stream).await;
        done_tx.send(()).unwrap();
        server.await.unwrap();
        client.disconnect().await;

        let snapshot = item.unwrap().unwrap();
        assert_eq!(
            snapshot_rows(&snapshot),
            [("AvailableFunds", "60.00"), ("NetLiquidation", "100.00")]
        );
    }

    // The dropped session took the request with it, so no cancel precedes the new request
    #[tokio::test]
    async fn test_account_summary_stream_reopens_after_connection_lost() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (consumed_tx, consumed_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let (request_id, _) = read_account_summary_request(&mut socket).await;
            send_account_summary(&mut socket, request_id, &[("NetLiquidation", "100.00")]).await;
            consumed_rx.await.unwrap();
            drop(socket);

            let mut socket = accept_fake_tws(&listener).await;
            let (request_id, before) = read_account_summary_request(&mut socket).await;
            send_account_summary(&mut socket, request_id, &[("NetLiquidation", "200.00")]).await;
            let _ = done_rx.await;
            before
        });
        let (client, mut stream) = connect_summary_stream(address).await;

        let first = next_item(&mut stream).await;
        consumed_tx.send(()).unwrap();
        let gap = next_item(&mut stream).await;
        let second = next_item(&mut stream).await;
        done_tx.send(()).unwrap();
        let before = server.await.unwrap();
        client.disconnect().await;

        assert_eq!(
            snapshot_rows(&first.unwrap().unwrap()),
            [("NetLiquidation", "100.00")]
        );
        assert!(matches!(
            gap.unwrap().unwrap_err(),
            ibapi::Error::Gap(Gap::Reconnected)
        ));
        assert_eq!(
            snapshot_rows(&second.unwrap().unwrap()),
            [("NetLiquidation", "200.00")]
        );
        assert_eq!(before, Vec::<i32>::new());
    }

    // The reconnect gives up, so the wait for the link fails and its error is the last item
    #[tokio::test]
    async fn test_account_summary_stream_ends_when_reconnect_gives_up() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (consumed_tx, consumed_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let (request_id, _) = read_account_summary_request(&mut socket).await;
            send_account_summary(&mut socket, request_id, &[("NetLiquidation", "100.00")]).await;
            consumed_rx.await.unwrap();
            drop(socket);
            drop(listener);
        });
        let client = Arc::new(
            Client::builder()
                .address(address.to_string())
                .client_id(7)
                .max_reconnect_attempts(1)
                .connect()
                .await
                .unwrap(),
        );
        let mut stream = subscribe_account_summary_snapshots(&client).await.unwrap();

        let first = next_item(&mut stream).await;
        consumed_tx.send(()).unwrap();
        let last = next_item(&mut stream).await;
        let after = next_item(&mut stream).await;
        server.await.unwrap();
        client.disconnect().await;

        assert!(first.unwrap().is_ok());
        assert!(matches!(
            last.unwrap().unwrap_err(),
            ibapi::Error::ConnectionFailed
        ));
        assert!(after.is_none());
    }

    #[rstest]
    #[case::first(0, 1)]
    #[case::second(1, 2)]
    #[case::third(2, 3)]
    #[case::fourth(3, 5)]
    #[case::fifth(4, 8)]
    #[case::sixth(5, 13)]
    #[case::seventh(6, 21)]
    #[case::ceiling(7, 30)]
    #[case::stays_at_ceiling(8, 30)]
    #[case::stays_at_ceiling_later(200, 30)]
    fn test_next_reopen_delay_follows_the_fibonacci_schedule_to_the_ceiling(
        #[case] after: usize,
        #[case] seconds: u64,
    ) {
        let mut state = (1, 2);
        let mut delay = std::time::Duration::ZERO;

        for _ in 0..=after {
            delay = next_reopen_delay(&mut state);
        }

        assert_eq!(delay, std::time::Duration::from_secs(seconds));
    }

    // The client closes its notice stream at shutdown, which ends a delay that would last an hour
    #[tokio::test]
    async fn test_account_summary_stream_delay_ends_at_client_shutdown() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            read_account_summary_request(&mut socket).await;
            let _ = done_rx.await;
        });
        let (client, mut stream) = connect_summary_stream(address).await;

        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                wait_reopen_delay(&mut stream.notices, std::time::Duration::from_secs(3_600)),
                client.disconnect()
            )
        })
        .await
        .unwrap();
        done_tx.send(()).unwrap();
        server.await.unwrap();

        assert!(matches!(result, Err(ibapi::Error::Shutdown)));
    }

    #[rstest]
    #[case::ended(false)]
    #[case::transient_reopen_error(true)]
    #[tokio::test]
    async fn test_account_summary_recovers_after_server_ends_a_request(#[case] retry: bool) {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (consumed_tx, consumed_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let (request, _) = read_account_summary_request(&mut socket).await;
            send_account_summary(&mut socket, request, &[("NetLiquidation", "100.00")]).await;
            consumed_rx.await.unwrap();
            socket
                .write_all(&error_frame(
                    request,
                    322,
                    "Server error when processing an API request",
                ))
                .await
                .unwrap();
            let (mut request, _) = read_account_summary_request(&mut socket).await;

            if retry {
                socket
                    .write_all(&error_frame(
                        request,
                        322,
                        "Server error when processing an API request",
                    ))
                    .await
                    .unwrap();
                (request, _) = read_account_summary_request(&mut socket).await;
            }

            send_account_summary(&mut socket, request, &[("NetLiquidation", "200.00")]).await;
            done_rx.await.unwrap();
        });
        let (client, mut stream) = connect_summary_stream(address).await;
        let first = next_item(&mut stream).await.unwrap().unwrap();
        consumed_tx.send(()).unwrap();
        let snapshot = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(item) = stream.next().await {
                if let Ok(snapshot) = item {
                    return Some(snapshot);
                }
            }
            None
        })
        .await
        .unwrap();
        assert_eq!(snapshot_rows(&first), [("NetLiquidation", "100.00")]);
        assert_eq!(
            snapshot.as_ref().map(snapshot_rows),
            Some(vec![("NetLiquidation", "200.00")]),
        );
        done_tx.send(()).unwrap();
        server.await.unwrap();
        client.disconnect().await;
    }

    // The request rejection is an error item, which ends the stream
    #[tokio::test]
    async fn test_account_summary_stream_ends_after_an_error_item() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;

            let mut socket = accept_fake_tws(&listener).await;
            let (request_id, _) = read_account_summary_request(&mut socket).await;
            socket
                .write_all(&error_frame(request_id, 321, "Error validating request"))
                .await
                .unwrap();
            let _ = done_rx.await;
        });
        let (client, mut stream) = connect_summary_stream(address).await;

        let error = next_item(&mut stream).await;
        let after = next_item(&mut stream).await;
        done_tx.send(()).unwrap();
        server.await.unwrap();
        client.disconnect().await;

        let error = error.unwrap().unwrap_err();
        assert!(
            matches!(&error, ibapi::Error::Notice(notice) if notice.code == 321),
            "{error:?}"
        );
        assert!(after.is_none());
    }

    // A cancelled request yields the library's cancellation, which keeps the stream until the
    // library ends it
    #[tokio::test]
    async fn test_account_summary_stream_keeps_a_cancelled_request_until_it_ends() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let (request_id, _) = read_account_summary_request(&mut socket).await;
            send_account_summary(&mut socket, request_id, &[("NetLiquidation", "100.00")]).await;
            read_message_ids(&mut socket).await
        });
        let (client, mut stream) = connect_summary_stream(address).await;

        let first = next_item(&mut stream).await;
        stream.snapshots.as_ref().unwrap().cancel().await;
        let cancelled = next_item(&mut stream).await;
        let ended = next_item(&mut stream).await;
        let after = next_item(&mut stream).await;
        client.disconnect().await;
        let ids = server.await.unwrap();

        assert!(first.unwrap().is_ok());
        assert!(matches!(
            cancelled.unwrap().unwrap_err(),
            ibapi::Error::Cancelled
        ));
        assert!(ended.is_none());
        assert!(after.is_none());
        assert_eq!(ids, vec![63]);
    }

    // A 1102 keeps the request and its rows: the next push folds into the rows of the first
    #[tokio::test]
    async fn test_account_summary_stream_keeps_rows_across_1102() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (consumed_tx, consumed_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let (request_id, _) = read_account_summary_request(&mut socket).await;
            send_account_summary(&mut socket, request_id, &[("NetLiquidation", "100.00")]).await;
            consumed_rx.await.unwrap();
            socket
                .write_all(&error_frame(
                    -1,
                    1102,
                    "Connectivity between IB and TWS has been restored- data maintained.",
                ))
                .await
                .unwrap();
            send_account_summary(&mut socket, request_id, &[("AvailableFunds", "60.00")]).await;
            read_message_ids(&mut socket).await
        });
        let (client, mut stream) = connect_summary_stream(address).await;

        let first = next_item(&mut stream).await;
        consumed_tx.send(()).unwrap();
        let second = next_item(&mut stream).await;
        client.disconnect().await;
        let ids = server.await.unwrap();

        assert_eq!(
            snapshot_rows(&first.unwrap().unwrap()),
            [("NetLiquidation", "100.00")]
        );
        assert_eq!(
            snapshot_rows(&second.unwrap().unwrap()),
            [("AvailableFunds", "60.00"), ("NetLiquidation", "100.00")]
        );
        assert_eq!(ids, Vec::<i32>::new());
    }

    // The notice stream drops what a slow reader leaves unread, and a dropped notice may have
    // been a 1101
    #[tokio::test]
    async fn test_account_summary_stream_reopens_after_notice_lag() {
        use tokio::io::AsyncWriteExt;

        const NOTICES: usize = 1_100;
        // ibapi's capacity of the notice fan-out (`BROADCAST_CHANNEL_CAPACITY`), whatever the
        // client's channel capacity
        const NOTICE_CAPACITY: usize = 1_024;
        const MARKER: &str = "Test notices sent";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (consumed_tx, consumed_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let (request_id, _) = read_account_summary_request(&mut socket).await;
            send_account_summary(&mut socket, request_id, &[("NetLiquidation", "100.00")]).await;
            consumed_rx.await.unwrap();

            for _ in 0..NOTICES {
                socket
                    .write_all(&error_frame(
                        -1,
                        2104,
                        "Market data farm connection is OK:usfarm",
                    ))
                    .await
                    .unwrap();
            }
            socket
                .write_all(&error_frame(-1, 2104, MARKER))
                .await
                .unwrap();

            let (request_id, before) = read_account_summary_request(&mut socket).await;
            send_account_summary(&mut socket, request_id, &[("NetLiquidation", "200.00")]).await;
            let _ = done_rx.await;
            before
        });
        let (client, mut stream) = connect_summary_stream(address).await;
        let mut observer = client.notice_stream();

        let first = next_item(&mut stream).await;
        consumed_tx.send(()).unwrap();

        while let Some(event) = observer.next().await {
            if matches!(&event, NoticeEvent::Notice(notice) if notice.message == MARKER) {
                break;
            }
        }
        let gap = next_item(&mut stream).await;
        let open_after_gap = stream.is_open();
        let second = next_item(&mut stream).await;
        done_tx.send(()).unwrap();
        let before = server.await.unwrap();
        client.disconnect().await;

        assert!(first.unwrap().is_ok());
        assert!(open_after_gap);
        let gap = gap.unwrap().unwrap_err();
        assert!(
            matches!(
                gap,
                ibapi::Error::Gap(Gap::Lagged { skipped })
                    if skipped == (NOTICES + 1 - NOTICE_CAPACITY) as u64
            ),
            "{gap:?}"
        );
        assert_eq!(
            snapshot_rows(&second.unwrap().unwrap()),
            [("NetLiquidation", "200.00")]
        );
        assert_eq!(before, vec![63]);
    }

    // Cancelling the session task while it waits for the link sends nothing after the reconnect
    #[tokio::test]
    async fn test_account_summary_task_cancel_while_waiting_for_the_link_sends_nothing() {
        use std::time::Duration;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (consumed_tx, consumed_rx) = tokio::sync::oneshot::channel::<()>();
        let (reconnected_tx, reconnected_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let (request_id, _) = read_account_summary_request(&mut socket).await;
            send_account_summary(&mut socket, request_id, &[("NetLiquidation", "100.00")]).await;
            consumed_rx.await.unwrap();
            drop(socket);

            let mut socket = accept_fake_tws(&listener).await;
            reconnected_tx.send(()).unwrap();
            read_message_ids(&mut socket).await
        });
        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let tasks = TaskGroup::new();
        let (snapshot_tx, mut snapshots) = tokio::sync::mpsc::unbounded_channel();
        stream_account_summary(
            &client,
            Ustr::from("DU123"),
            Duration::from_secs(5),
            &tasks,
            move |snapshot| snapshot_tx.send(snapshot).unwrap(),
        )
        .await
        .unwrap();
        let first = snapshots.recv().await;
        consumed_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while client.is_connected() {
            assert!(std::time::Instant::now() < deadline, "the link stayed up");
            tokio::task::yield_now().await;
        }

        tasks.begin_shutdown();
        tasks
            .finish_shutdown(Duration::from_secs(5), Duration::from_secs(1))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), reconnected_rx)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), client.wait_connected())
            .await
            .unwrap()
            .unwrap();
        client.disconnect().await;
        let ids = server.await.unwrap();

        assert!(first.is_some());
        assert!(snapshots.try_recv().is_err());
        assert_eq!(ids, Vec::<i32>::new());
    }

    // A task cancel during the refresh leaves the old request cancelled and the replacement
    // requested. The limiter delays the replacement because the cancel uses the send budget.
    #[tokio::test]
    async fn test_account_summary_refresh_finishes_after_the_caller_is_cancelled() {
        use std::time::Duration;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (consumed_tx, consumed_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let (request_id, _) = read_account_summary_request(&mut socket).await;
            send_account_summary(&mut socket, request_id, &[("NetLiquidation", "100.00")]).await;
            consumed_rx.await.unwrap();
            let (_, ids) = read_account_summary_request(&mut socket).await;
            ids
        });
        let client = Arc::new(
            Client::builder()
                .address(address.to_string())
                .client_id(7)
                .rate_limiter(RateLimiter::per_second(1))
                .connect()
                .await
                .unwrap(),
        );
        let mut stream = subscribe_account_summary_snapshots(&client).await.unwrap();
        let first = next_item(&mut stream).await;
        consumed_tx.send(()).unwrap();

        let invalidated = stream.snapshots.take();
        tokio::select! {
            biased;
            _ = stream.reopen(ibapi::Error::Gap(Gap::Reconnected), invalidated) => {
                panic!("the refresh finished before the caller was cancelled");
            }
            () = std::future::ready(()) => {}
        }
        let ids = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("the fake venue did not receive the replacement request")
            .unwrap();
        client.disconnect().await;

        assert!(first.unwrap().is_ok());
        assert_eq!(ids, vec![63]);
    }

    // The request the PnL stream holds is opened after its notice stream exists, so a 1101 cannot
    // void it unseen: the request that checks the subscription is cancelled, and the stream sends
    // its own
    #[tokio::test]
    async fn test_pnl_stream_opens_its_own_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let mut ids = Vec::new();

            while ids.len() < 3 {
                let frame = read_ib_frame(&mut socket).await.unwrap();
                ids.push(frame_message_id(&frame));
            }
            seen_tx.send(()).unwrap();
            read_message_ids(&mut socket).await;
            ids
        });
        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let tasks = TaskGroup::new();

        subscribe_pnl(&client, Ustr::from("DU123"), &tasks)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), seen_rx)
            .await
            .unwrap()
            .unwrap();
        client.disconnect().await;
        let ids = server.await.unwrap();

        assert_eq!(ids, vec![292, 293, 292]);
    }

    fn margin_summary(tag: &str, value: &str, currency: &str) -> AccountSummary {
        AccountSummary {
            account: "DU123".to_string(),
            tag: tag.to_string(),
            value: value.to_string(),
            currency: currency.to_string(),
        }
    }

    fn account_value(account: Option<&str>, key: &str, value: &str) -> AccountValue {
        AccountValue {
            key: key.to_string(),
            value: value.to_string(),
            currency: "USD".to_string(),
            account: account.map(str::to_string),
        }
    }

    fn balances_from_summaries(summaries: &[AccountSummary]) -> Vec<AccountBalance> {
        let mut balances = Vec::new();
        for summary in summaries {
            merge_account_summary_balance(&mut balances, summary).unwrap();
        }

        finalize_account_summary_balances(balances).unwrap()
    }

    #[rstest]
    #[case(Some("U7654321"), "IB-TEST-U7654321", "U7654321")]
    #[case(Some("IB_LIVE-U1234567"), "IB_LIVE-U1234567", "U1234567")]
    #[case(Some("IB-TEST-U7654321"), "IB-TEST-U7654321", "U7654321")]
    #[case(None, "IB-TEST-001", "001")]
    #[case(None, "IB-001", "001")]
    fn test_ib_account_code_prefers_configured_bare_code(
        #[case] configured: Option<&str>,
        #[case] account_id: &str,
        #[case] expected: &str,
    ) {
        let code = ib_account_code(configured, AccountId::from(account_id));

        assert_eq!(code.as_str(), expected);
    }

    #[rstest]
    fn test_parse_currency_rejects_empty_string() {
        let result = parse_currency("");
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "Account summary currency was empty",
        );
    }

    #[rstest]
    fn test_net_liquidation_merge_clamps_free_to_total() {
        let merged = balances_from_summaries(&[
            margin_summary(AccountSummaryTags::AVAILABLE_FUNDS, "120.00", "USD"),
            margin_summary(AccountSummaryTags::NET_LIQUIDATION, "100.00", "USD"),
        ])
        .remove(0);

        assert_eq!(merged.total.as_decimal(), "100.00".parse().unwrap());
        assert_eq!(merged.locked.as_decimal(), "0.00".parse().unwrap());
        assert_eq!(merged.free.as_decimal(), "100.00".parse().unwrap());
    }

    #[rstest]
    fn test_account_summary_balance_merge_is_order_independent() {
        let summaries = [
            margin_summary(AccountSummaryTags::TOTAL_CASH_VALUE, "80.00", "USD"),
            margin_summary(AccountSummaryTags::SETTLED_CASH, "75.00", "USD"),
            margin_summary(AccountSummaryTags::AVAILABLE_FUNDS, "60.00", "USD"),
            margin_summary(AccountSummaryTags::BUYING_POWER, "120.00", "USD"),
            margin_summary(AccountSummaryTags::NET_LIQUIDATION, "100.00", "USD"),
        ];
        let reversed = [
            margin_summary(AccountSummaryTags::NET_LIQUIDATION, "100.00", "USD"),
            margin_summary(AccountSummaryTags::BUYING_POWER, "120.00", "USD"),
            margin_summary(AccountSummaryTags::AVAILABLE_FUNDS, "60.00", "USD"),
            margin_summary(AccountSummaryTags::SETTLED_CASH, "75.00", "USD"),
            margin_summary(AccountSummaryTags::TOTAL_CASH_VALUE, "80.00", "USD"),
        ];

        let forward = balances_from_summaries(&summaries);
        let reverse = balances_from_summaries(&reversed);

        assert_eq!(forward, reverse);
        assert_eq!(forward.len(), 1);
        assert_eq!(forward[0].total, Money::from("100.00 USD"));
        assert_eq!(forward[0].locked, Money::from("40.00 USD"));
        assert_eq!(forward[0].free, Money::from("60.00 USD"));
    }

    #[rstest]
    fn test_account_summary_rows_without_currency_are_ignored() {
        // IB reports ratio tags such as `Cushion` with an empty currency. Neither merge may
        // treat that as a parse failure; the account is built from the currency-bearing rows.
        let cushion = margin_summary(AccountSummaryTags::CUSHION, "0.95", "");
        let mut margins: Vec<MarginBalance> = Vec::new();

        merge_account_summary_margin(&mut margins, &cushion);
        let balances = balances_from_summaries(&[
            cushion,
            margin_summary(AccountSummaryTags::NET_LIQUIDATION, "1000.00", "EUR"),
        ]);

        assert!(margins.is_empty());
        assert_eq!(
            balances,
            vec![
                AccountBalance::from_total_and_locked(
                    Decimal::new(100_000, 2),
                    Decimal::ZERO,
                    Currency::EUR(),
                )
                .unwrap()
            ]
        );
    }

    #[rstest]
    fn test_merge_account_summary_margin_combines_init_and_maint() {
        // Regression: `INIT_MARGIN_REQ` and `MAINT_MARGIN_REQ` arrive as separate
        // summary entries. The merge must land in a single `MarginBalance` per
        // currency so neither half overwrites the other once the account-wide
        // store keys by `Currency`.
        let mut margins: Vec<MarginBalance> = Vec::new();

        merge_account_summary_margin(
            &mut margins,
            &margin_summary(AccountSummaryTags::INIT_MARGIN_REQ, "500.00", "USD"),
        );
        merge_account_summary_margin(
            &mut margins,
            &margin_summary(AccountSummaryTags::MAINT_MARGIN_REQ, "250.00", "USD"),
        );

        assert_eq!(margins.len(), 1);
        let margin = &margins[0];
        assert!(margin.instrument_id.is_none());
        assert_eq!(margin.currency, Currency::USD());
        assert_eq!(margin.initial, Money::from("500.00 USD"));
        assert_eq!(margin.maintenance, Money::from("250.00 USD"));
    }

    #[rstest]
    fn test_merge_account_summary_margin_order_independent() {
        // Arrival order should not matter.
        let mut margins: Vec<MarginBalance> = Vec::new();

        merge_account_summary_margin(
            &mut margins,
            &margin_summary(AccountSummaryTags::MAINT_MARGIN_REQ, "250.00", "USD"),
        );
        merge_account_summary_margin(
            &mut margins,
            &margin_summary(AccountSummaryTags::INIT_MARGIN_REQ, "500.00", "USD"),
        );

        assert_eq!(margins.len(), 1);
        let margin = &margins[0];
        assert_eq!(margin.initial, Money::from("500.00 USD"));
        assert_eq!(margin.maintenance, Money::from("250.00 USD"));
    }

    #[rstest]
    fn test_merge_account_summary_margin_separates_currencies() {
        let mut margins: Vec<MarginBalance> = Vec::new();

        merge_account_summary_margin(
            &mut margins,
            &margin_summary(AccountSummaryTags::INIT_MARGIN_REQ, "500.00", "USD"),
        );
        merge_account_summary_margin(
            &mut margins,
            &margin_summary(AccountSummaryTags::INIT_MARGIN_REQ, "400.00", "EUR"),
        );

        assert_eq!(margins.len(), 2);
        let usd = margins
            .iter()
            .find(|m| m.currency == Currency::USD())
            .unwrap();
        let eur = margins
            .iter()
            .find(|m| m.currency == Currency::EUR())
            .unwrap();
        assert_eq!(usd.initial, Money::from("500.00 USD"));
        assert_eq!(eur.initial, Money::from("400.00 EUR"));
    }

    #[rstest]
    #[case(Some("DU123"), true)]
    #[case(None, true)]
    #[case(Some("DU999"), false)]
    fn test_merge_account_value_filters_by_account(
        #[case] account: Option<&str>,
        #[case] expected_inserted: bool,
    ) {
        let mut info = IndexMap::new();

        merge_account_value(
            &mut info,
            "DU123",
            &account_value(account, "PostExpirationExcess", "-326492.00"),
        );

        let info = Params::new(info);
        assert_eq!(
            info.get_str("PostExpirationExcess"),
            expected_inserted.then_some("-326492.00"),
        );
    }

    #[rstest]
    fn test_merge_account_value_keeps_summary_tags_and_overwrites_same_key() {
        let mut info = IndexMap::from([(
            AccountSummaryTags::TOTAL_CASH_VALUE.to_string(),
            serde_json::Value::from("1000.00"),
        )]);

        merge_account_value(
            &mut info,
            "DU123",
            &account_value(Some("DU123"), "PostExpirationMargin", "391668.36"),
        );
        merge_account_value(
            &mut info,
            "DU123",
            &account_value(
                Some("DU123"),
                AccountSummaryTags::TOTAL_CASH_VALUE,
                "1250.50",
            ),
        );

        let info = Params::new(info);
        assert_eq!(info.len(), 2);
        assert_eq!(info.get_str("TotalCashValue"), Some("1250.50"));
        assert_eq!(info.get_str("PostExpirationMargin"), Some("391668.36"));
    }

    #[rstest]
    fn test_accumulate_account_summary_keeps_only_the_configured_account() {
        let mut snapshot = AccountSummarySnapshot::default();
        for summary in [
            margin_summary(AccountSummaryTags::NET_LIQUIDATION, "1000.50", "USD"),
            margin_summary(AccountSummaryTags::INIT_MARGIN_REQ, "200.00", "USD"),
            margin_summary(AccountSummaryTags::MAINT_MARGIN_REQ, "150.00", "USD"),
            AccountSummary {
                account: "DU999".to_string(),
                tag: AccountSummaryTags::NET_LIQUIDATION.to_string(),
                value: "5.00".to_string(),
                currency: "USD".to_string(),
            },
        ] {
            snapshot.apply(summary);
        }

        let accumulator = accumulate_account_summary(&snapshot, ustr::Ustr::from("DU123"));

        assert_eq!(
            finalize_account_summary_balances(accumulator.balances).unwrap(),
            vec![
                AccountBalance::from_total_and_free(
                    Decimal::new(100_050, 2),
                    Decimal::new(100_050, 2),
                    Currency::USD()
                )
                .unwrap()
            ]
        );
        assert_eq!(
            accumulator.margins,
            vec![MarginBalance::new(
                Money::new(200.0, Currency::USD()),
                Money::new(150.0, Currency::USD()),
                None,
            )]
        );
        assert_eq!(
            accumulator.info.into_iter().collect::<Vec<_>>(),
            vec![
                (
                    "InitMarginReq".to_string(),
                    serde_json::Value::from("200.00")
                ),
                (
                    "MaintMarginReq".to_string(),
                    serde_json::Value::from("150.00")
                ),
                (
                    "NetLiquidation".to_string(),
                    serde_json::Value::from("1000.50")
                ),
            ]
        );
    }

    fn ledger_value(account: &str, key: &str, value: &str, currency: &str) -> AccountMultiValue {
        AccountMultiValue {
            account: account.to_string(),
            key: key.to_string(),
            value: value.to_string(),
            currency: currency.to_string(),
            ..Default::default()
        }
    }

    fn account_ledger(rows: &[(&str, &str, &str)]) -> AccountLedger {
        let mut ledger = AccountLedger::default();
        for &(key, value, currency) in rows {
            ledger.merge(
                Ustr::from("DU123"),
                &ledger_value("DU123", key, value, currency),
            );
        }
        ledger
    }

    // A summary of a paper account with a USD base currency
    fn usd_summary() -> AccountSnapshot {
        (
            vec![
                AccountBalance::from_total_and_free(
                    dec!(717572.60),
                    dec!(689371.21),
                    Currency::USD(),
                )
                .unwrap(),
            ],
            vec![MarginBalance::new(
                Money::from("27984.64 USD"),
                Money::from("22899.02 USD"),
                None,
            )],
            Some(Params::new(IndexMap::from([(
                "NetLiquidation".to_string(),
                "717572.60".into(),
            )]))),
        )
    }

    fn balance(total: &str, locked: &str, free: &str) -> AccountBalance {
        AccountBalance::new(Money::from(total), Money::from(locked), Money::from(free))
    }

    // The ledger rows of a paper account, with a dividend and a currency IB lists accrued interest
    // for but no cash added
    #[rstest]
    fn test_account_balances_report_cash_per_currency() {
        let mut ledger = account_ledger(&[
            ("$LEDGER-CashBalance", "464217.0236", "USD"),
            ("$LEDGER-CashBalance", "-194.72", "EUR"),
            ("CashBalance", "-4061.332", "HKD"),
            ("$LEDGER-CashBalance", "-88.796", "GBP"),
            ("$LEDGER-CashBalance", "463377.5241", "BASE"),
            ("$LEDGER-TotalCashBalance", "1.00", "CHF"),
            ("$LEDGER-StockMarketValue", "253976.08", "USD"),
            ("$LEDGER-AccruedCash", "216.75", "USD"),
            ("$LEDGER-AccruedCash", "0.00", "EUR"),
            ("$LEDGER-AccruedCash", "-7.80", "HKD"),
            ("$LEDGER-AccruedCash", "1.25", "CHF"),
            ("$LEDGER-AccruedCash", "215.75", "BASE"),
            ("$LEDGER-NetDividend", "0.00", "USD"),
            ("$LEDGER-NetDividend", "12.50", "GBP"),
        ]);
        let other_account = ledger.merge(
            Ustr::from("DU123"),
            &ledger_value("DU456", "CashBalance", "1.00", "NOK"),
        );
        let summary = usd_summary();

        let (balances, margins, info) = cash_snapshot(&summary, &ledger).unwrap();

        assert!(!other_account);
        assert_eq!(
            balances,
            vec![
                balance("-194.72 EUR", "-194.72 EUR", "0 EUR"),
                balance("-88.80 GBP", "-88.80 GBP", "0 GBP"),
                balance("-4061.33 HKD", "-4061.33 HKD", "0 HKD"),
                balance("464217.02 USD", "0 USD", "464217.02 USD"),
            ]
        );
        assert_eq!(margins, summary.1);
        let info = info.unwrap();
        assert_eq!(info.get_str("NetLiquidation"), Some("717572.60"));
        assert_eq!(
            info.get_bool(BALANCES_SNAPSHOT_COMPLETE_INFO_KEY),
            Some(true)
        );
        assert_eq!(info.get_bool(BALANCES_ARE_CASH_INFO_KEY), Some(true));
        assert_eq!(
            info.get(BALANCES_ACCRUED_INFO_KEY),
            Some(&serde_json::json!({
                "CHF": "1.25",
                "GBP": "12.50",
                "HKD": "-7.80",
                "USD": "216.75",
            }))
        );
    }

    #[rstest]
    #[case::base_negative("USD", "-500", balance("-500 USD", "-1500 USD", "1000 USD"))]
    #[case::base_above_available("USD", "5000", balance("5000 USD", "4000 USD", "1000 USD"))]
    #[case::other_positive("EUR", "300", balance("300 EUR", "0 EUR", "300 EUR"))]
    #[case::other_negative("EUR", "-300", balance("-300 EUR", "-300 EUR", "0 EUR"))]
    fn test_account_free_balance_follows_the_base_currency(
        #[case] currency: &str,
        #[case] cash: &str,
        #[case] expected: AccountBalance,
    ) {
        let summary = (
            vec![
                AccountBalance::from_total_and_free(dec!(10000), dec!(1000), Currency::USD())
                    .unwrap(),
            ],
            Vec::new(),
            None,
        );
        let ledger = account_ledger(&[("CashBalance", cash, currency)]);

        let (balances, _, info) = cash_snapshot(&summary, &ledger).unwrap();

        assert_eq!(balances, vec![expected]);
        assert_eq!(info.unwrap().get(BALANCES_ACCRUED_INFO_KEY), None);
    }

    #[rstest]
    fn test_account_state_needs_a_cash_balance() {
        let ledger = account_ledger(&[("AccruedCash", "1.25", "USD")]);

        let error = cash_snapshot(&usd_summary(), &ledger).unwrap_err();

        assert_eq!(error.to_string(), "IB account ledger has no cash balance");
    }

    #[rstest]
    fn test_account_ledger_registers_unlisted_currency() {
        let ledger = account_ledger(&[("CashBalance", "10.50", "AED")]);

        let aed = Currency::try_from_str("AED").unwrap();
        assert_eq!((aed.precision, aed.currency_type), (2, CurrencyType::Fiat));
        assert_eq!(ledger.cash, IndexMap::from([(aed, dec!(10.50))]));
    }

    // Returns the ID of the next account ledger request
    async fn read_ledger_request(socket: &mut tokio::net::TcpStream) -> i32 {
        loop {
            let frame = read_ib_frame(socket).await.unwrap();

            if frame_message_id(&frame) == 276 {
                return proto_varint_value(&frame[5..]);
            }
        }
    }

    // The ledger is delivered whole: at IB's end marker, then once per batch of changed rows.
    // After a 1101 the request sent again replaces it, without the currency that is gone
    #[rstest]
    #[tokio::test]
    async fn test_account_ledger_stream_delivers_whole_ledgers() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (update_tx, update_rx) = tokio::sync::oneshot::channel::<()>();
        let (lose_tx, lose_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request_id = read_ledger_request(&mut socket).await;
            let rows = [("CashBalance", "100", "USD"), ("CashBalance", "-5", "HKD")];

            for frame in account_ledger_frames(request_id, "DU123", &rows) {
                socket.write_all(&frame).await.unwrap();
            }
            update_rx.await.unwrap();
            let changes: Vec<u8> = [("CashBalance", "200", "USD"), ("CashBalance", "-6", "HKD")]
                .into_iter()
                .flat_map(|row| account_ledger_row(request_id, "DU123", row))
                .collect();
            socket.write_all(&changes).await.unwrap();
            lose_rx.await.unwrap();
            socket
                .write_all(&error_frame(
                    -1,
                    1101,
                    "Connectivity between IB and TWS has been restored- data lost.",
                ))
                .await
                .unwrap();
            let request_id = read_ledger_request(&mut socket).await;

            for frame in
                account_ledger_frames(request_id, "DU123", &[("CashBalance", "300", "USD")])
            {
                socket.write_all(&frame).await.unwrap();
            }

            while read_ib_frame(&mut socket).await.is_some() {}
        });

        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let tasks = TaskGroup::new();
        let (ledger_tx, mut ledgers) = tokio::sync::mpsc::unbounded_channel();
        let timeout = std::time::Duration::from_secs(10);
        stream_account_ledger(
            &client,
            Ustr::from("DU123"),
            timeout,
            &tasks,
            move |ledger| {
                ledger_tx.send(ledger.map(|ledger| ledger.cash)).unwrap();
            },
        )
        .await
        .unwrap();

        let mut next = async || {
            tokio::time::timeout(timeout, ledgers.recv())
                .await
                .unwrap()
                .unwrap()
        };
        let first = next().await;
        update_tx.send(()).unwrap();
        let updated = next().await;
        lose_tx.send(()).unwrap();
        let lost = next().await;
        let restored = next().await;
        tasks.cancellation_token().cancel();
        client.disconnect().await;
        server.await.unwrap();

        let usd = Currency::USD();
        let hkd = Currency::HKD();
        assert_eq!(
            first,
            Some(IndexMap::from([(usd, dec!(100)), (hkd, dec!(-5))]))
        );
        assert_eq!(
            updated,
            Some(IndexMap::from([(usd, dec!(200)), (hkd, dec!(-6))]))
        );
        assert_eq!(lost, None);
        assert_eq!(restored, Some(IndexMap::from([(usd, dec!(300))])));
    }

    #[derive(Clone, Copy, Debug)]
    enum LedgerFault {
        Error,
        Decode,
        NoticeLag,
        RowLag,
    }

    // The frames that end or gap the ledger request `request_id`
    fn ledger_fault_frames(fault: LedgerFault, request_id: i32) -> Vec<u8> {
        // More than ibapi's capacity of 1024 for the notice fan-out and for a subscription
        const FRAMES: usize = 1_100;

        match fault {
            LedgerFault::Error => error_frame(request_id, 322, "Error processing request"),
            LedgerFault::Decode => {
                // A key that is not UTF-8
                let mut row = Vec::new();
                proto_varint_field(&mut row, 1, request_id as u64);
                proto_bytes_field(&mut row, 4, &[0xff, 0xfe]);
                proto_frame(273, &row)
            }
            LedgerFault::NoticeLag => {
                error_frame(-1, 2104, "Market data farm connection is OK").repeat(FRAMES)
            }
            LedgerFault::RowLag => {
                account_ledger_row(request_id, "DU123", ("CashBalance", "1", "CHF")).repeat(FRAMES)
            }
        }
    }

    // A ledger that ends or drops rows is requested again, and replaces the one before it, without
    // the currency that is gone
    #[rstest]
    #[case::error(LedgerFault::Error)]
    #[case::decode(LedgerFault::Decode)]
    #[case::notice_lag(LedgerFault::NoticeLag)]
    #[case::row_lag(LedgerFault::RowLag)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_account_ledger_stream_requests_the_ledger_again(#[case] fault: LedgerFault) {
        use tokio::io::AsyncWriteExt;

        const MARKER: &str = "Test fault sent";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (fault_tx, fault_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request_id = read_ledger_request(&mut socket).await;
            let rows = [("CashBalance", "100", "USD"), ("CashBalance", "-5", "HKD")];

            for frame in account_ledger_frames(request_id, "DU123", &rows) {
                socket.write_all(&frame).await.unwrap();
            }
            fault_rx.await.unwrap();
            let fault = ledger_fault_frames(fault, request_id);
            socket.write_all(&fault).await.unwrap();
            socket
                .write_all(&error_frame(-1, 2104, MARKER))
                .await
                .unwrap();
            let request_id = read_ledger_request(&mut socket).await;

            for frame in
                account_ledger_frames(request_id, "DU123", &[("CashBalance", "300", "USD")])
            {
                socket.write_all(&frame).await.unwrap();
            }

            while read_ib_frame(&mut socket).await.is_some() {}
        });

        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let mut notices = client.notice_stream();
        let tasks = TaskGroup::new();
        let (ledger_tx, mut ledgers) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release = parking_lot::Mutex::new(Some(release_rx));
        let timeout = std::time::Duration::from_secs(10);
        // The first ledger is delivered before the call returns, and its callback blocks, so the
        // fault goes out while the call is still running
        let subscribed = stream_account_ledger(
            &client,
            Ustr::from("DU123"),
            timeout,
            &tasks,
            move |ledger| {
                ledger_tx.send(ledger.map(|ledger| ledger.cash)).unwrap();

                // Holds the reader of the first ledger back until the fault has arrived, so a
                // flood of frames leaves it behind
                if let Some(release) = release.lock().take() {
                    release.recv().unwrap();
                }
            },
        );
        let faulted = async {
            let first = tokio::time::timeout(timeout, ledgers.recv()).await.unwrap();
            fault_tx.send(()).unwrap();

            while let Some(event) = notices.next().await {
                if matches!(&event, NoticeEvent::Notice(notice) if notice.message == MARKER) {
                    break;
                }
            }
            release_tx.send(()).unwrap();
            first
        };
        let (subscribed, first) = tokio::join!(subscribed, faulted);
        subscribed.unwrap();

        let mut next = async || {
            tokio::time::timeout(timeout, ledgers.recv())
                .await
                .unwrap()
                .unwrap()
        };
        let delivered = [first.unwrap(), next().await, next().await];
        tasks.cancellation_token().cancel();
        client.disconnect().await;
        server.await.unwrap();

        let usd = Currency::USD();
        let hkd = Currency::HKD();
        assert_eq!(
            delivered,
            [
                Some(IndexMap::from([(usd, dec!(100)), (hkd, dec!(-5))])),
                None,
                Some(IndexMap::from([(usd, dec!(300))])),
            ]
        );
    }

    // The client closes its notice stream at shutdown, which ends the wait before the next request
    #[tokio::test]
    async fn test_account_ledger_stream_ends_at_shutdown_before_the_next_request() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request_id = read_ledger_request(&mut socket).await;

            for frame in
                account_ledger_frames(request_id, "DU123", &[("CashBalance", "100", "USD")])
            {
                socket.write_all(&frame).await.unwrap();
            }
            socket
                .write_all(&ledger_fault_frames(LedgerFault::Error, request_id))
                .await
                .unwrap();
            let mut ledger_requests = 1;

            while let Some(frame) = read_ib_frame(&mut socket).await {
                ledger_requests += i32::from(frame_message_id(&frame) == 276);
            }
            ledger_requests
        });

        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let tasks = TaskGroup::new();
        let (ledger_tx, mut ledgers) = tokio::sync::mpsc::unbounded_channel();
        let timeout = std::time::Duration::from_secs(10);
        stream_account_ledger(
            &client,
            Ustr::from("DU123"),
            timeout,
            &tasks,
            move |ledger| {
                // The receiver is gone once the test has ended
                let _ = ledger_tx.send(ledger.map(|ledger| ledger.cash));
            },
        )
        .await
        .unwrap();

        let mut next = async || tokio::time::timeout(timeout, ledgers.recv()).await.unwrap();
        let first = next().await;
        let invalidated = next().await;
        client.disconnect().await;
        // The task drops its callback, and so the sender, when it ends
        let ended = next().await;
        let ledger_requests = server.await.unwrap();

        assert_eq!(
            first,
            Some(Some(IndexMap::from([(Currency::USD(), dec!(100))])))
        );
        assert_eq!(invalidated, Some(None));
        assert_eq!(ended, None);
        assert_eq!(ledger_requests, 1);
    }

    // A request sent again gets `timeout` to reach IB's end marker, whether the adapter or a 1101
    // caused it, and is then sent once more. Shutdown ends that wait
    #[tokio::test]
    async fn test_account_ledger_stream_requests_an_unended_ledger_again() {
        use std::time::Duration;

        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            sync::mpsc,
            time,
        };

        // ReqAccountUpdatesMulti and CancelAccountUpdatesMulti
        const REQUEST: i32 = 276;
        const CANCEL: i32 = 277;

        // Keeps the runtime busy, so the paused clock only moves when the test advances it
        async fn received<T>(receiver: &mut mpsc::UnboundedReceiver<T>) -> T {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);

            loop {
                if let Ok(item) = receiver.try_recv() {
                    return item;
                }
                assert!(std::time::Instant::now() < deadline, "nothing arrived");
                tokio::task::yield_now().await;
            }
        }
        async fn assert_nothing_sent(frames: &mut mpsc::UnboundedReceiver<(i32, i32)>) {
            let until = std::time::Instant::now() + Duration::from_millis(100);

            while std::time::Instant::now() < until {
                tokio::task::yield_now().await;
            }
            assert_eq!(frames.try_recv().ok(), None);
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (frame_tx, mut frames) = mpsc::unbounded_channel();
        let (send_tx, mut send_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let server = tokio::spawn(async move {
            let socket = accept_fake_tws(&listener).await;
            let (mut reader, mut writer) = socket.into_split();

            tokio::spawn(async move {
                while let Some(bytes) = send_rx.recv().await {
                    writer.write_all(&bytes).await.unwrap();
                }
            });

            while let Ok(length) = reader.read_u32().await {
                let mut frame = vec![0; length as usize];
                reader.read_exact(&mut frame).await.unwrap();
                let id = frame_message_id(&frame);

                if id == REQUEST || id == CANCEL {
                    frame_tx
                        .send((id, proto_varint_value(&frame[5..])))
                        .unwrap();
                }
            }
        });

        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let (ledger_tx, mut ledgers) = mpsc::unbounded_channel();
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let timeout = Duration::from_secs(10);
        let ledger = |request_id, cash| {
            account_ledger_frames(request_id, "DU123", &[("CashBalance", cash, "USD")]).concat()
        };
        // Runs on the test's runtime, whose clock the test controls
        let forwarder = tokio::spawn({
            let client = Arc::clone(&client);
            async move {
                forward_account_ledger(
                    &client,
                    Ustr::from("DU123"),
                    timeout,
                    first_tx,
                    move |ledger| {
                        ledger_tx.send(ledger.map(|ledger| ledger.cash)).unwrap();
                    },
                )
                .await;
            }
        });
        let (_, first_id) = frames.recv().await.unwrap();
        send_tx.send(ledger(first_id, "100")).unwrap();
        first_rx.await.unwrap();

        send_tx
            .send(error_frame(first_id, 322, "Error processing request"))
            .unwrap();
        // The request that ended is sent again after its delay, and IB sends no end marker
        let mut sent = vec![frames.recv().await.unwrap()];

        while sent.last().unwrap().0 != REQUEST {
            sent.push(frames.recv().await.unwrap());
        }
        let second_id = sent.last().unwrap().1;
        time::pause();
        send_tx
            .send(account_ledger_row(
                second_id,
                "DU123",
                ("CashBalance", "200", "USD"),
            ))
            .unwrap();
        time::advance(timeout.saturating_sub(Duration::from_secs(1))).await;
        assert_nothing_sent(&mut frames).await;
        time::advance(Duration::from_secs(2)).await;
        let cancel_second = received(&mut frames).await;
        let (_, third_id) = received(&mut frames).await;
        send_tx.send(ledger(third_id, "300")).unwrap();

        let mut delivered = Vec::new();

        while delivered.last() != Some(&Some(IndexMap::from([(Currency::USD(), dec!(300))]))) {
            delivered.push(received(&mut ledgers).await);
        }
        // The end marker ends the wait
        time::advance(timeout * 2).await;
        assert_nothing_sent(&mut frames).await;

        send_tx
            .send(error_frame(
                -1,
                1101,
                "Connectivity between IB and TWS has been restored- data lost.",
            ))
            .unwrap();
        let cancel_third = received(&mut frames).await;
        let (_, fourth_id) = received(&mut frames).await;
        // The ledger is withheld, so the timeout of the request sent for the 1101 runs
        assert_eq!(received(&mut ledgers).await, None);
        time::advance(timeout + Duration::from_secs(1)).await;
        let cancel_fourth = received(&mut frames).await;
        let fifth = received(&mut frames).await;

        time::resume();
        client.disconnect().await;
        // Well before the request's timeout
        tokio::time::timeout(Duration::from_secs(5), forwarder)
            .await
            .unwrap()
            .unwrap();
        server.await.unwrap();

        assert_eq!(cancel_second, (CANCEL, second_id));
        assert_eq!(cancel_third, (CANCEL, third_id));
        assert_eq!(cancel_fourth, (CANCEL, fourth_id));
        assert_eq!(fifth.0, REQUEST);
        assert_eq!(
            delivered,
            [
                Some(IndexMap::from([(Currency::USD(), dec!(100))])),
                None,
                None,
                Some(IndexMap::from([(Currency::USD(), dec!(300))])),
            ]
        );
    }

    // While the ledger is requested again, a new summary must not publish the cash of the old one
    #[tokio::test]
    async fn test_account_state_waits_for_the_ledger_that_is_requested_again() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (fault_tx, fault_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let (mut summary_id, mut ledger_id, mut dumped) = (None, None, false);

            while summary_id.is_none() || ledger_id.is_none() || !dumped {
                let frame = read_ib_frame(&mut socket).await.unwrap();

                match frame_message_id(&frame) {
                    262 => {
                        let request_id = proto_varint_value(&frame[5..]);
                        let rows = [("NetLiquidation", "1000"), ("AvailableFunds", "50")];
                        send_account_summary(&mut socket, request_id, &rows).await;
                        summary_id = Some(request_id);
                    }
                    206 if frame.get(5) == Some(&1) => {
                        socket.write_all(&proto_frame(254, &[])).await.unwrap();
                        dumped = true;
                    }
                    276 => {
                        let request_id = proto_varint_value(&frame[5..]);
                        let rows = [("CashBalance", "100", "USD")];

                        for frame in account_ledger_frames(request_id, "DU123", &rows) {
                            socket.write_all(&frame).await.unwrap();
                        }
                        ledger_id = Some(request_id);
                    }
                    _ => {}
                }
            }
            fault_rx.await.unwrap();
            let fault = ledger_fault_frames(LedgerFault::Error, ledger_id.unwrap());
            socket.write_all(&fault).await.unwrap();

            // The cancel of the failed request shows that the ledger has seen the error
            while frame_message_id(&read_ib_frame(&mut socket).await.unwrap()) != 277 {}
            let mut request_id = None;

            // The account updates dump of the second summary shows that the first was handled
            for net_liquidation in ["2000", "3000"] {
                let rows = [
                    ("NetLiquidation", net_liquidation),
                    ("AvailableFunds", "50"),
                ];
                send_account_summary(&mut socket, summary_id.unwrap(), &rows).await;

                loop {
                    let frame = read_ib_frame(&mut socket).await.unwrap();

                    match frame_message_id(&frame) {
                        276 => request_id = Some(proto_varint_value(&frame[5..])),
                        206 if frame.get(5) == Some(&1) => break,
                        _ => {}
                    }
                }
                socket.write_all(&proto_frame(254, &[])).await.unwrap();
            }

            while let Some(frame) = read_ib_frame(&mut socket).await {
                if frame_message_id(&frame) == 276 {
                    request_id = Some(proto_varint_value(&frame[5..]));
                }

                if let Some(request_id) = request_id.take() {
                    let rows = [("CashBalance", "300", "USD")];

                    for frame in account_ledger_frames(request_id, "DU123", &rows) {
                        socket.write_all(&frame).await.unwrap();
                    }
                }
            }
        });

        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let tasks = TaskGroup::new();
        let (state_tx, mut states) = tokio::sync::mpsc::unbounded_channel();
        let timeout = std::time::Duration::from_secs(10);
        stream_account_state(
            &client,
            Ustr::from("DU123"),
            None,
            timeout,
            &tasks,
            move |(balances, _, _)| {
                // The receiver is gone once the test has ended
                let _ = state_tx.send(balances);
            },
        )
        .await
        .unwrap();

        let mut next = async || {
            tokio::time::timeout(timeout, states.recv())
                .await
                .unwrap()
                .unwrap()
        };
        let first = next().await;
        fault_tx.send(()).unwrap();
        let second = next().await;
        tasks.cancellation_token().cancel();
        client.disconnect().await;
        server.await.unwrap();

        assert_eq!(first, vec![balance("100 USD", "50 USD", "50 USD")]);
        assert_eq!(second, vec![balance("300 USD", "250 USD", "50 USD")]);
    }

    // Answers the account summary, the account updates dump, and the account ledger until the
    // client closes, and returns the message IDs it received
    async fn serve_account_state(listener: tokio::net::TcpListener) -> Vec<i32> {
        use tokio::io::AsyncWriteExt;

        let mut socket = accept_fake_tws(&listener).await;
        let mut requests = Vec::new();

        while let Some(frame) = read_ib_frame(&mut socket).await {
            let message_id = frame_message_id(&frame);
            requests.push(message_id);

            match message_id {
                262 => {
                    let request_id = proto_varint_value(&frame[5..]);
                    let rows = [
                        ("NetLiquidation", "717572.60"),
                        ("AvailableFunds", "689371.21"),
                    ];
                    send_account_summary(&mut socket, request_id, &rows).await;
                }
                206 if frame.get(5) == Some(&1) => {
                    socket.write_all(&proto_frame(254, &[])).await.unwrap();
                }
                276 => {
                    let request_id = proto_varint_value(&frame[5..]);
                    let rows = [
                        ("CashBalance", "464217.0236", "USD"),
                        ("CashBalance", "-194.72", "EUR"),
                    ];

                    for frame in account_ledger_frames(request_id, "DU123", &rows) {
                        socket.write_all(&frame).await.unwrap();
                    }
                }
                _ => {}
            }
        }
        requests
    }

    #[rstest]
    #[case::cash_per_currency(
        None,
        vec![
            balance("-194.72 EUR", "-194.72 EUR", "0 EUR"),
            balance("464217.02 USD", "0 USD", "464217.02 USD"),
        ],
        true
    )]
    #[case::base_currency(
        Some(Currency::USD()),
        vec![balance("717572.60 USD", "28201.39 USD", "689371.21 USD")],
        false
    )]
    #[tokio::test]
    async fn test_account_state_reads_the_ledger_without_a_base_currency(
        #[case] base_currency: Option<Currency>,
        #[case] expected: Vec<AccountBalance>,
        #[case] reads_ledger: bool,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_account_state(listener));
        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let tasks = TaskGroup::new();
        let (state_tx, mut states) = tokio::sync::mpsc::unbounded_channel();
        let timeout = std::time::Duration::from_secs(10);

        stream_account_state(
            &client,
            Ustr::from("DU123"),
            base_currency,
            timeout,
            &tasks,
            move |snapshot| state_tx.send(snapshot).unwrap(),
        )
        .await
        .unwrap();

        let streamed = tokio::time::timeout(timeout, states.recv())
            .await
            .unwrap()
            .unwrap();
        tasks.cancellation_token().cancel();
        let queried = subscribe_account_state(&client, Ustr::from("DU123"), base_currency, timeout)
            .await
            .unwrap();
        client.disconnect().await;
        let requests = server.await.unwrap();

        for (balances, _, info) in [streamed, queried] {
            let info = info.unwrap();
            assert_eq!(balances, expected);
            assert_eq!(
                info.get_bool(BALANCES_ARE_CASH_INFO_KEY),
                reads_ledger.then_some(true)
            );
            assert_eq!(
                info.get_bool(BALANCES_ARE_EQUITY_INFO_KEY),
                (!reads_ledger).then_some(true)
            );
        }
        assert_eq!(requests.contains(&276), reads_ledger);
    }

    // A total taken from another tag is not the account's equity
    #[rstest]
    #[case::net_liquidation("NetLiquidation", Some(true))]
    #[case::total_cash("TotalCashValue", None)]
    fn test_equity_snapshot_marks_a_net_liquidation_total(
        #[case] tag: &str,
        #[case] expected: Option<bool>,
    ) {
        let info = Params::new(IndexMap::from([(tag.to_string(), "1000".into())]));

        let (_, _, info) = equity_snapshot((vec![], vec![], Some(info)));

        assert_eq!(
            info.unwrap().get_bool(BALANCES_ARE_EQUITY_INFO_KEY),
            expected
        );
    }
}
