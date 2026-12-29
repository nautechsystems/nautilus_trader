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

//! Binary option market lifecycle state, window transitions, and settlement
//! close publication for the Lighter data client.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use dashmap::{DashMap, mapref::entry::Entry};
use nautilus_common::{
    live::{
        dst::time::{Duration, Instant},
        sender::EventSender,
    },
    messages::DataEvent,
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{Data, InstrumentClose, InstrumentStatus},
    enums::{InstrumentCloseType, MarketStatusAction},
    identifiers::InstrumentId,
    types::Price,
};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    common::{
        enums::LighterMarketStatus,
        parse::parse_millis_to_nanos,
        settlement::{observe_close_price, publish_instrument_close},
    },
    http::{models::LighterBinaryOptionMarketStats, parse::BinaryOptionBookLifecycle},
};

const REASON_PRE_OPEN: &str = "pre-open";
const REASON_FROZEN: &str = "frozen";
const REASON_TRADING_WINDOW_ENDED: &str = "trading-window-ended";
const REASON_WAITING_FOR_SETTLEMENT: &str = "waiting-for-settlement";
const REASON_IN_SETTLEMENT: &str = "in-settlement";
const REASON_SETTLED: &str = "settled";
const REASON_INACTIVE: &str = "inactive";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BinaryOptionLifecycleKind {
    Status,
    Close,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BinaryOptionLifecycleFlags {
    status: bool,
    close: bool,
}

impl BinaryOptionLifecycleFlags {
    fn is_empty(self) -> bool {
        !self.status && !self.close
    }

    fn insert(&mut self, kind: BinaryOptionLifecycleKind) {
        match kind {
            BinaryOptionLifecycleKind::Status => self.status = true,
            BinaryOptionLifecycleKind::Close => self.close = true,
        }
    }

    fn remove(&mut self, kind: BinaryOptionLifecycleKind) {
        match kind {
            BinaryOptionLifecycleKind::Status => self.status = false,
            BinaryOptionLifecycleKind::Close => self.close = false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct BinaryOptionLifecycleSubscription {
    market_id: Option<i64>,
    flags: BinaryOptionLifecycleFlags,
    ws_subscribed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResolvedBinaryOptionStatus {
    action: MarketStatusAction,
    reason: Option<&'static str>,
    is_trading: Option<bool>,
    is_quoting: Option<bool>,
}

#[derive(Clone, Debug)]
struct BinaryOptionLifecycleEntry {
    market_id: i64,
    status: LighterMarketStatus,
    is_frozen: bool,
    start_ms: i64,
    end_ms: i64,
    price_decimals: u8,
    settlement_cap: i32,
    settlement_price_ticks: Option<i32>,
    last_emitted_status: Option<ResolvedBinaryOptionStatus>,
    last_evaluated_ms: i64,
    last_ws_status_epoch: u64,
    confirmed_close: Option<InstrumentClose>,
    close_published: bool,
}

impl BinaryOptionLifecycleEntry {
    fn from_book(lifecycle: BinaryOptionBookLifecycle) -> Self {
        let settlement_price_ticks = (lifecycle.status == LighterMarketStatus::Settled)
            .then_some(lifecycle.settlement_price_ticks)
            .flatten();

        Self {
            market_id: lifecycle.market_id,
            status: lifecycle.status,
            is_frozen: lifecycle.is_frozen,
            start_ms: lifecycle.start_ms,
            end_ms: lifecycle.end_ms,
            price_decimals: lifecycle.price_decimals,
            settlement_cap: lifecycle.settlement_cap,
            settlement_price_ticks,
            last_emitted_status: None,
            last_evaluated_ms: 0,
            last_ws_status_epoch: 0,
            confirmed_close: None,
            close_published: false,
        }
    }

    fn update_from_book(&mut self, lifecycle: BinaryOptionBookLifecycle, rest_fetch_epoch: u64) {
        self.market_id = lifecycle.market_id;

        // Settlement states are strictly monotonic. For pre-settlement statuses
        // (`Active` / `Inactive`), only apply REST when no newer WebSocket status
        // arrived after the REST request began, preserving both stale-REST
        // protection and genuine `Active -> Inactive` deactivations.
        let incoming_rank = settlement_rank(lifecycle.status);
        let current_rank = settlement_rank(self.status);
        if incoming_rank > current_rank
            || (incoming_rank == current_rank && rest_fetch_epoch >= self.last_ws_status_epoch)
        {
            self.status = lifecycle.status;
        }

        self.is_frozen = lifecycle.is_frozen;
        self.start_ms = lifecycle.start_ms;
        self.end_ms = lifecycle.end_ms;
        self.price_decimals = lifecycle.price_decimals;
        self.settlement_cap = lifecycle.settlement_cap;

        // Only record settlement_price_ticks from an authoritative REST `Settled` book;
        // unsettled Lighter books may carry placeholder values.
        if lifecycle.status == LighterMarketStatus::Settled
            && lifecycle.settlement_price_ticks.is_some()
        {
            self.settlement_price_ticks = lifecycle.settlement_price_ticks;
        }
    }

    fn confirm_settlement_close(
        &mut self,
        sender: &EventSender<DataEvent>,
        instrument_id: InstrumentId,
        now: UnixNanos,
    ) {
        if self.status != LighterMarketStatus::Settled {
            return;
        }

        let Some(ticks) = self.settlement_price_ticks else {
            return;
        };

        if !(0..=self.settlement_cap).contains(&ticks) {
            log::warn!(
                "Ignoring out-of-range Lighter settlement_price {ticks} for {instrument_id} \
                 (cap={})",
                self.settlement_cap,
            );
            return;
        }

        let price = match Price::from_decimal_dp(
            Decimal::new(i64::from(ticks), u32::from(self.price_decimals)),
            self.price_decimals,
        ) {
            Ok(price) => price,
            Err(e) => {
                log::error!(
                    "Failed to build Lighter settlement close price for {instrument_id}: {e}"
                );
                return;
            }
        };

        observe_close_price(sender, instrument_id, price);

        if let Some(existing) = self.confirmed_close {
            if existing.close_price != price {
                log::error!(
                    "Refusing to overwrite Lighter settlement close price for {instrument_id}: \
                     existing={}, received={price}",
                    existing.close_price,
                );
            }

            return;
        }

        self.confirmed_close = Some(InstrumentClose::new(
            instrument_id,
            price,
            InstrumentCloseType::ContractExpired,
            now,
            now,
        ));
    }

    fn resolve_status(&self, now_ms: i64) -> Option<ResolvedBinaryOptionStatus> {
        match self.status {
            LighterMarketStatus::Unknown => None,
            LighterMarketStatus::Settled => Some(ResolvedBinaryOptionStatus {
                action: MarketStatusAction::NotAvailableForTrading,
                reason: Some(REASON_SETTLED),
                is_trading: Some(false),
                is_quoting: Some(false),
            }),
            LighterMarketStatus::InSettlement => Some(ResolvedBinaryOptionStatus {
                action: MarketStatusAction::PostClose,
                reason: Some(REASON_IN_SETTLEMENT),
                is_trading: Some(false),
                is_quoting: Some(false),
            }),
            LighterMarketStatus::WaitingForSettlement => Some(ResolvedBinaryOptionStatus {
                action: MarketStatusAction::Close,
                reason: Some(REASON_WAITING_FOR_SETTLEMENT),
                is_trading: Some(false),
                is_quoting: Some(false),
            }),
            LighterMarketStatus::Inactive => {
                if now_ms < self.start_ms {
                    Some(ResolvedBinaryOptionStatus {
                        action: MarketStatusAction::PreOpen,
                        reason: Some(REASON_PRE_OPEN),
                        is_trading: Some(false),
                        is_quoting: Some(false),
                    })
                } else {
                    Some(ResolvedBinaryOptionStatus {
                        action: MarketStatusAction::NotAvailableForTrading,
                        reason: Some(REASON_INACTIVE),
                        is_trading: Some(false),
                        is_quoting: Some(false),
                    })
                }
            }
            LighterMarketStatus::Active => {
                if now_ms < self.start_ms {
                    Some(ResolvedBinaryOptionStatus {
                        action: MarketStatusAction::PreOpen,
                        reason: Some(REASON_PRE_OPEN),
                        is_trading: Some(false),
                        is_quoting: Some(false),
                    })
                } else if now_ms >= self.end_ms {
                    Some(ResolvedBinaryOptionStatus {
                        action: MarketStatusAction::Close,
                        reason: Some(REASON_TRADING_WINDOW_ENDED),
                        is_trading: Some(false),
                        is_quoting: Some(false),
                    })
                } else if self.is_frozen {
                    Some(ResolvedBinaryOptionStatus {
                        action: MarketStatusAction::Pause,
                        reason: Some(REASON_FROZEN),
                        is_trading: Some(false),
                        is_quoting: Some(false),
                    })
                } else {
                    Some(ResolvedBinaryOptionStatus {
                        action: MarketStatusAction::Trading,
                        reason: None,
                        is_trading: Some(true),
                        is_quoting: Some(true),
                    })
                }
            }
        }
    }

    fn advance_evaluated_ms(&mut self, now_ms: i64) -> i64 {
        self.last_evaluated_ms = self.last_evaluated_ms.max(now_ms);
        self.last_evaluated_ms
    }

    fn next_status_if_changed(
        &mut self,
        instrument_id: InstrumentId,
        now_ms: i64,
        warn_unknown: bool,
    ) -> Option<ResolvedBinaryOptionStatus> {
        let eval_ms = self.advance_evaluated_ms(now_ms);

        let Some(resolved) = self.resolve_status(eval_ms) else {
            if warn_unknown {
                log::warn!(
                    "Skipping Lighter binary option status for {instrument_id}: unknown status",
                );
            }

            return None;
        };

        if self.last_emitted_status == Some(resolved) {
            None
        } else {
            self.last_emitted_status = Some(resolved);
            Some(resolved)
        }
    }

    fn next_boundary_ms(&self, now_ms: i64) -> Option<i64> {
        match self.status {
            LighterMarketStatus::Inactive if now_ms < self.start_ms => Some(self.start_ms),
            LighterMarketStatus::Active => {
                if now_ms < self.start_ms {
                    Some(self.start_ms)
                } else if now_ms < self.end_ms {
                    Some(self.end_ms)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

const SETTLEMENT_REFRESH_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug)]
struct SettlementRefreshState {
    in_flight: bool,
    cooldown_until: Option<Instant>,
}

#[derive(Debug)]
pub(super) struct BinaryOptionLifecycle {
    entries: DashMap<InstrumentId, BinaryOptionLifecycleEntry>,
    subscriptions: DashMap<InstrumentId, BinaryOptionLifecycleSubscription>,
    generations: DashMap<InstrumentId, u64>,
    next_generation: AtomicU64,
    ws_status_epoch: AtomicU64,
    // Tracks per-market settlement refresh in-flight state and post-exhaustion
    // cooldown so repeated WS frames cannot trigger unbounded polling cycles.
    settlement_refreshes: DashMap<i64, SettlementRefreshState>,
    window_notify: Arc<tokio::sync::Notify>,
}

impl Default for BinaryOptionLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl BinaryOptionLifecycle {
    pub(super) fn new() -> Self {
        Self {
            entries: DashMap::new(),
            subscriptions: DashMap::new(),
            generations: DashMap::new(),
            next_generation: AtomicU64::new(1),
            ws_status_epoch: AtomicU64::new(0),
            settlement_refreshes: DashMap::new(),
            window_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub(super) fn ws_status_epoch(&self) -> u64 {
        self.ws_status_epoch.load(Ordering::Acquire)
    }

    pub(super) fn notify_handle(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.window_notify)
    }

    pub(super) fn clear_subscriptions(&self) {
        self.subscriptions.clear();
        self.generations.clear();
        self.settlement_refreshes.clear();

        for mut entry in self.entries.iter_mut() {
            entry.last_emitted_status = None;
        }
    }

    pub(super) fn clear_all(&self) {
        self.clear_subscriptions();
        self.entries.clear();
    }

    pub(super) fn has_entry(&self, instrument_id: &InstrumentId) -> bool {
        self.entries.contains_key(instrument_id)
    }

    pub(super) fn is_status_subscribed(&self, instrument_id: &InstrumentId) -> bool {
        self.subscriptions
            .get(instrument_id)
            .is_some_and(|sub| sub.flags.status)
    }

    pub(super) fn is_close_subscribed(&self, instrument_id: &InstrumentId) -> bool {
        self.subscriptions
            .get(instrument_id)
            .is_some_and(|sub| sub.flags.close)
    }

    pub(super) fn is_subscribed_any(&self, instrument_id: &InstrumentId) -> bool {
        self.subscriptions
            .get(instrument_id)
            .is_some_and(|sub| !sub.flags.is_empty())
    }

    pub(super) fn has_confirmed_close(&self, instrument_id: &InstrumentId) -> bool {
        self.entries
            .get(instrument_id)
            .is_some_and(|entry| entry.confirmed_close.is_some())
    }

    /// Registers lifecycle subscription intent for an uncached binary option
    /// while retaining its resolved `market_id` for recovery refreshes without
    /// opening the WebSocket stream until the initial REST lookup completes.
    pub(super) fn register_pending_subscription(
        &self,
        instrument_id: InstrumentId,
        kind: BinaryOptionLifecycleKind,
        market_id: Option<i64>,
    ) {
        let _generation_entry = self
            .generations
            .entry(instrument_id)
            .or_insert_with(|| self.next_generation.fetch_add(1, Ordering::Relaxed));

        match self.subscriptions.entry(instrument_id) {
            Entry::Occupied(mut entry) => {
                let sub = entry.get_mut();
                sub.flags.insert(kind);

                if sub.market_id.is_none() {
                    sub.market_id = market_id;
                }
            }
            Entry::Vacant(entry) => {
                let mut sub = BinaryOptionLifecycleSubscription {
                    market_id,
                    flags: BinaryOptionLifecycleFlags::default(),
                    ws_subscribed: false,
                };

                sub.flags.insert(kind);
                entry.insert(sub);
            }
        }

        if kind == BinaryOptionLifecycleKind::Status {
            self.window_notify.notify_one();
        }
    }

    /// Registers a status or close subscription for `instrument_id`.
    ///
    /// Returns `Some((market_id, generation))` when the caller should subscribe
    /// to `bo_market_stats/{market_id}` on the WebSocket.
    pub(super) fn activate_subscription(
        &self,
        instrument_id: InstrumentId,
        kind: BinaryOptionLifecycleKind,
        market_id: Option<i64>,
    ) -> Option<(i64, u64)> {
        let generation_entry = self
            .generations
            .entry(instrument_id)
            .or_insert_with(|| self.next_generation.fetch_add(1, Ordering::Relaxed));
        let generation = *generation_entry;

        let resolved_market_id = market_id.or_else(|| {
            self.entries
                .get(&instrument_id)
                .map(|entry| entry.market_id)
        });

        let subscribe_market_id = match self.subscriptions.entry(instrument_id) {
            Entry::Occupied(mut entry) => {
                let sub = entry.get_mut();
                sub.flags.insert(kind);

                if sub.market_id.is_none() {
                    sub.market_id = resolved_market_id;
                }

                if !sub.ws_subscribed
                    && let Some(id) = sub.market_id
                {
                    sub.ws_subscribed = true;
                    Some(id)
                } else {
                    None
                }
            }
            Entry::Vacant(entry) => {
                let ws_subscribed = resolved_market_id.is_some();

                let mut sub = BinaryOptionLifecycleSubscription {
                    market_id: resolved_market_id,
                    flags: BinaryOptionLifecycleFlags::default(),
                    ws_subscribed,
                };

                sub.flags.insert(kind);
                entry.insert(sub);
                resolved_market_id
            }
        };

        drop(generation_entry);

        if kind == BinaryOptionLifecycleKind::Status {
            self.window_notify.notify_one();
        }

        subscribe_market_id.map(|id| (id, generation))
    }

    /// Ensures `bo_market_stats/{market_id}` is marked for subscription after
    /// an uncached binary option finishes its initial REST fetch.
    pub(super) fn ensure_ws_subscription(
        &self,
        instrument_id: InstrumentId,
        market_id: i64,
    ) -> Option<(i64, u64)> {
        let generation = self.generations.get(&instrument_id).map(|g| *g)?;

        let should_subscribe = match self.subscriptions.entry(instrument_id) {
            Entry::Occupied(mut entry) => {
                let sub = entry.get_mut();
                if sub.flags.is_empty() {
                    false
                } else {
                    sub.market_id = Some(market_id);

                    if sub.ws_subscribed {
                        false
                    } else {
                        sub.ws_subscribed = true;
                        true
                    }
                }
            }
            Entry::Vacant(_) => false,
        };

        should_subscribe.then_some((market_id, generation))
    }

    pub(super) fn is_active_generation(
        &self,
        instrument_id: &InstrumentId,
        generation: u64,
    ) -> bool {
        self.generations
            .get(instrument_id)
            .is_some_and(|current| *current == generation)
            && self
                .subscriptions
                .get(instrument_id)
                .is_some_and(|sub| !sub.flags.is_empty() && sub.ws_subscribed)
    }

    /// Returns active lifecycle subscriptions currently marked as WebSocket-subscribed
    /// so refresh/reconnect paths can reconcile any topics dropped after a rejected replay.
    pub(super) fn active_ws_subscriptions(&self) -> Vec<(InstrumentId, i64, u64)> {
        let candidates: Vec<(InstrumentId, Option<i64>)> = self
            .subscriptions
            .iter()
            .filter(|entry| !entry.value().flags.is_empty() && entry.value().ws_subscribed)
            .map(|entry| (*entry.key(), entry.value().market_id))
            .collect();

        let mut active = Vec::new();

        for (instrument_id, sub_market_id) in candidates {
            let Some(generation) = self.generations.get(&instrument_id).map(|g| *g) else {
                continue;
            };

            let market_id =
                sub_market_id.or_else(|| self.entries.get(&instrument_id).map(|e| e.market_id));

            if let Some(market_id) = market_id {
                active.push((instrument_id, market_id, generation));
            }
        }

        active.sort_unstable();
        active
    }

    pub(super) fn active_ws_subscription(
        &self,
        instrument_id: &InstrumentId,
    ) -> Option<(i64, u64)> {
        let generation = self.generations.get(instrument_id).map(|g| *g)?;
        let sub = self.subscriptions.get(instrument_id)?;
        if sub.flags.is_empty() || !sub.ws_subscribed {
            return None;
        }

        let market_id = sub
            .market_id
            .or_else(|| self.entries.get(instrument_id).map(|e| e.market_id))?;
        Some((market_id, generation))
    }

    /// Reclaims active lifecycle subscriptions whose `bo_market_stats` stream
    /// is not currently subscribed (for example after a failed subscribe
    /// rollback) so reconnect can re-issue them.
    pub(super) fn claim_pending_ws_subscriptions(&self) -> Vec<(InstrumentId, i64, u64)> {
        let candidates: Vec<InstrumentId> = self
            .subscriptions
            .iter()
            .filter(|entry| !entry.value().flags.is_empty() && !entry.value().ws_subscribed)
            .map(|entry| *entry.key())
            .collect();

        let mut pending = Vec::new();

        for instrument_id in candidates {
            let generation_entry = self
                .generations
                .entry(instrument_id)
                .or_insert_with(|| self.next_generation.fetch_add(1, Ordering::Relaxed));
            let generation = *generation_entry;

            let entry_market_id = self
                .entries
                .get(&instrument_id)
                .map(|entry| entry.market_id);

            if let Entry::Occupied(mut sub) = self.subscriptions.entry(instrument_id) {
                let state = sub.get_mut();
                if state.flags.is_empty() || state.ws_subscribed {
                    continue;
                }

                let Some(market_id) = state.market_id.or(entry_market_id) else {
                    continue;
                };

                state.market_id = Some(market_id);
                state.ws_subscribed = true;
                pending.push((instrument_id, market_id, generation));
            }
        }

        pending.sort_unstable();
        pending
    }

    pub(super) fn rollback_ws_subscription(
        &self,
        instrument_id: InstrumentId,
        failed_generation: u64,
    ) {
        let Entry::Occupied(generation) = self.generations.entry(instrument_id) else {
            return;
        };

        if *generation.get() != failed_generation {
            return;
        }

        if let Entry::Occupied(mut sub) = self.subscriptions.entry(instrument_id) {
            sub.get_mut().ws_subscribed = false;

            if sub.get().flags.is_empty() {
                sub.remove();
                generation.remove();
            }
        }
    }

    /// Clears a status or close subscription for `instrument_id`.
    ///
    /// Returns `Some(market_id)` when no lifecycle consumer remains and the
    /// caller should unsubscribe from `bo_market_stats/{market_id}`.
    pub(super) fn deactivate_subscription(
        &self,
        instrument_id: InstrumentId,
        kind: BinaryOptionLifecycleKind,
    ) -> Option<i64> {
        let (unsubscribe_market_id, clear_emitted_status) = {
            let generation = self.generations.entry(instrument_id);

            match self.subscriptions.entry(instrument_id) {
                Entry::Occupied(mut entry) => {
                    entry.get_mut().flags.remove(kind);
                    let clear_status = kind == BinaryOptionLifecycleKind::Status;

                    let market_id = if entry.get().flags.is_empty() {
                        if let Entry::Occupied(generation) = generation {
                            generation.remove();
                        }

                        let removed = entry.remove();
                        removed.ws_subscribed.then_some(removed.market_id).flatten()
                    } else {
                        None
                    };

                    (market_id, clear_status)
                }
                Entry::Vacant(_) => (None, false),
            }
        };

        // Acquire `entries` only after dropping `subscriptions` to preserve global lock order.
        if clear_emitted_status && let Some(mut state) = self.entries.get_mut(&instrument_id) {
            state.last_emitted_status = None;
        }

        unsubscribe_market_id
    }

    pub(super) fn subscribed_market_ids(&self) -> Vec<i64> {
        let subscribed: Vec<(InstrumentId, Option<i64>)> = self
            .subscriptions
            .iter()
            .filter(|entry| !entry.value().flags.is_empty())
            .map(|entry| (*entry.key(), entry.value().market_id))
            .collect();

        let mut ids: Vec<i64> = subscribed
            .into_iter()
            .filter_map(|(instrument_id, market_id)| {
                market_id.or_else(|| self.entries.get(&instrument_id).map(|e| e.market_id))
            })
            .collect();

        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Marks a settlement refresh in flight for `market_id`.
    ///
    /// Returns `Some(true)` on the first refresh for `market_id` (caller runs
    /// the bounded backoff retry cycle), `Some(false)` when retrying after the
    /// post-exhaustion cooldown elapsed (caller runs a single probe), or `None`
    /// while a lookup is already in flight or cooling down.
    pub(super) fn try_begin_settlement_refresh(&self, market_id: i64) -> Option<bool> {
        self.try_begin_settlement_refresh_at(market_id, Instant::now())
    }

    pub(super) fn try_begin_settlement_refresh_at(
        &self,
        market_id: i64,
        now: Instant,
    ) -> Option<bool> {
        match self.settlement_refreshes.entry(market_id) {
            Entry::Occupied(mut entry) => {
                let state = entry.get_mut();
                if state.in_flight || state.cooldown_until.is_some_and(|until| now < until) {
                    return None;
                }

                state.in_flight = true;
                state.cooldown_until = None;
                Some(false)
            }
            Entry::Vacant(entry) => {
                entry.insert(SettlementRefreshState {
                    in_flight: true,
                    cooldown_until: None,
                });

                Some(true)
            }
        }
    }

    /// Completes an in-flight settlement refresh for `market_id`.
    ///
    /// Clears tracking state when `clear_entry` is `true` (close confirmed or
    /// unsubscribed); otherwise records a cooldown window before another probe
    /// may start.
    pub(super) fn finish_settlement_refresh(&self, market_id: i64, clear_entry: bool) {
        self.finish_settlement_refresh_at(market_id, clear_entry, Instant::now());
    }

    pub(super) fn finish_settlement_refresh_at(
        &self,
        market_id: i64,
        clear_entry: bool,
        now: Instant,
    ) {
        if clear_entry {
            self.settlement_refreshes.remove(&market_id);
            return;
        }

        if let Entry::Occupied(mut entry) = self.settlement_refreshes.entry(market_id) {
            let state = entry.get_mut();
            state.in_flight = false;
            state.cooldown_until = Some(now + SETTLEMENT_REFRESH_COOLDOWN);
        }
    }

    pub(super) fn clear_settlement_refresh(&self, market_id: i64) {
        self.settlement_refreshes.remove(&market_id);
    }

    /// Applies an authoritative REST event book definition assuming the fetch
    /// began at the current WebSocket status epoch.
    pub(super) fn apply_book_lifecycle(
        &self,
        sender: &EventSender<DataEvent>,
        instrument_id: InstrumentId,
        lifecycle: BinaryOptionBookLifecycle,
        now: UnixNanos,
        emit_if_subscribed: bool,
    ) {
        self.apply_book_lifecycle_at_epoch(
            sender,
            instrument_id,
            lifecycle,
            now,
            self.ws_status_epoch(),
            emit_if_subscribed,
        );
    }

    /// Applies an authoritative REST event book definition fetched at
    /// `rest_fetch_epoch` and emits any newly transitioned status or confirmed
    /// close for active subscribers.
    pub(super) fn apply_book_lifecycle_at_epoch(
        &self,
        sender: &EventSender<DataEvent>,
        instrument_id: InstrumentId,
        lifecycle: BinaryOptionBookLifecycle,
        now: UnixNanos,
        rest_fetch_epoch: u64,
        emit_if_subscribed: bool,
    ) {
        let now_ms = unix_nanos_to_millis(now);
        let rest_settled = lifecycle.status == LighterMarketStatus::Settled;
        let mut notify_window = false;

        {
            let mut entry = self
                .entries
                .entry(instrument_id)
                .and_modify(|existing| {
                    let prev_start = existing.start_ms;
                    let prev_end = existing.end_ms;
                    let prev_status = existing.status;

                    existing.update_from_book(lifecycle, rest_fetch_epoch);

                    if prev_start != existing.start_ms
                        || prev_end != existing.end_ms
                        || prev_status != existing.status
                    {
                        notify_window = true;
                    }
                })
                .or_insert_with(|| {
                    notify_window = true;
                    BinaryOptionLifecycleEntry::from_book(lifecycle)
                });

            if rest_settled {
                entry.confirm_settlement_close(sender, instrument_id, now);
            }

            // Read subscription flags and send events under the entry lock so
            // status emissions stay in strict transition order and concurrent
            // close subscriptions cannot miss a newly confirmed close.
            if emit_if_subscribed
                && self.is_status_subscribed(&instrument_id)
                && let Some(resolved) = entry.next_status_if_changed(instrument_id, now_ms, true)
            {
                send_binary_option_status(sender, instrument_id, resolved, now, now);
            }

            if emit_if_subscribed && self.is_close_subscribed(&instrument_id) {
                publish_entry_close(sender, &mut entry);
            }
        }

        if notify_window {
            self.window_notify.notify_one();
        }
    }

    /// Applies a WebSocket `bo_market_stats` update.
    ///
    /// Returns `Some(market_id)` when `stats.status` reports `Settled` before
    /// an authoritative REST `settlement_price` has been confirmed, so the
    /// caller can trigger a single-market REST refresh.
    pub(super) fn apply_market_stats(
        &self,
        sender: &EventSender<DataEvent>,
        instrument_id: InstrumentId,
        stats: &LighterBinaryOptionMarketStats,
        timestamp_ms: u64,
        now: UnixNanos,
    ) -> Option<i64> {
        let now_ms = unix_nanos_to_millis(now);
        let ts_event = parse_millis_to_nanos(timestamp_ms).unwrap_or(now);

        let mut refresh_market_id = None;
        let notify_window;

        {
            let mut entry = self.entries.get_mut(&instrument_id)?;

            let prev_status = entry.status;

            if settlement_rank(stats.status) >= settlement_rank(entry.status) {
                entry.status = stats.status;
            }

            if entry.status != prev_status {
                entry.last_ws_status_epoch =
                    self.ws_status_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            }

            notify_window = entry.status != prev_status;

            if self.is_status_subscribed(&instrument_id)
                && let Some(resolved) = entry.next_status_if_changed(instrument_id, now_ms, true)
            {
                send_binary_option_status(sender, instrument_id, resolved, ts_event, now);
            }

            if entry.status == LighterMarketStatus::Settled
                && entry.confirmed_close.is_none()
                && self.is_subscribed_any(&instrument_id)
            {
                refresh_market_id = Some(entry.market_id);
            }
        }

        if notify_window {
            self.window_notify.notify_one();
        }

        refresh_market_id
    }

    /// Emits the cached status or an unpublished confirmed close immediately
    /// when a client subscribes to an already-loaded binary option.
    ///
    /// Returns `Some(market_id)` when a close subscription observes a settled
    /// market whose `settlement_price` has not yet been confirmed via REST.
    pub(super) fn emit_current_for_subscription(
        &self,
        sender: &EventSender<DataEvent>,
        instrument_id: InstrumentId,
        kind: BinaryOptionLifecycleKind,
        now: UnixNanos,
    ) -> Option<i64> {
        let now_ms = unix_nanos_to_millis(now);
        let mut entry = self.entries.get_mut(&instrument_id)?;

        match kind {
            BinaryOptionLifecycleKind::Status => {
                let eval_ms = entry.advance_evaluated_ms(now_ms);

                let Some(resolved) = entry.resolve_status(eval_ms) else {
                    log::warn!(
                        "Skipping Lighter binary option status for {instrument_id}: unknown status",
                    );
                    return None;
                };

                entry.last_emitted_status = Some(resolved);
                send_binary_option_status(sender, instrument_id, resolved, now, now);
                None
            }
            BinaryOptionLifecycleKind::Close => {
                if entry.confirmed_close.is_some() {
                    publish_entry_close(sender, &mut entry);
                    None
                } else if entry.status == LighterMarketStatus::Settled {
                    Some(entry.market_id)
                } else {
                    None
                }
            }
        }
    }

    /// Evaluates trading window open/close boundaries at `now` for all
    /// status-subscribed binary options and emits any newly reached transitions.
    pub(super) fn reconcile_windows(&self, sender: &EventSender<DataEvent>, now: UnixNanos) {
        let now_ms = unix_nanos_to_millis(now);
        let mut subscribed_ids: Vec<InstrumentId> = self
            .subscriptions
            .iter()
            .filter(|entry| entry.value().flags.status)
            .map(|entry| *entry.key())
            .collect();

        subscribed_ids.sort_unstable();

        for instrument_id in subscribed_ids {
            let Some(mut entry) = self.entries.get_mut(&instrument_id) else {
                continue;
            };

            if self.is_status_subscribed(&instrument_id)
                && let Some(resolved) = entry.next_status_if_changed(instrument_id, now_ms, false)
            {
                send_binary_option_status(sender, instrument_id, resolved, now, now);
            }
        }
    }

    /// Returns the duration until the earliest upcoming trading-window
    /// boundary among status-subscribed binary options, or `None` when none
    /// have future boundaries.
    pub(super) fn next_window_boundary_delay(&self, now: UnixNanos) -> Option<Duration> {
        let now_ms = unix_nanos_to_millis(now);
        let subscribed_ids: Vec<InstrumentId> = self
            .subscriptions
            .iter()
            .filter(|entry| entry.value().flags.status)
            .map(|entry| *entry.key())
            .collect();

        let mut earliest_boundary_ms: Option<i64> = None;

        for instrument_id in subscribed_ids {
            if let Some(entry) = self.entries.get(&instrument_id)
                && let Some(boundary_ms) = entry.next_boundary_ms(now_ms)
            {
                earliest_boundary_ms =
                    Some(earliest_boundary_ms.map_or(boundary_ms, |prev| prev.min(boundary_ms)));
            }
        }

        earliest_boundary_ms.map(|boundary_ms| {
            let delta_ms = boundary_ms.saturating_sub(now_ms).max(0) as u64;
            Duration::from_millis(delta_ms)
        })
    }
}

fn publish_entry_close(sender: &EventSender<DataEvent>, entry: &mut BinaryOptionLifecycleEntry) {
    if entry.close_published {
        return;
    }

    let Some(close) = entry.confirmed_close else {
        return;
    };

    match publish_instrument_close(sender, close) {
        Ok(true) => entry.close_published = true,
        Ok(false) => {}
        Err(e) => {
            log::error!(
                "Failed to publish Lighter binary option instrument close for {}: {e}",
                close.instrument_id,
            );
        }
    }
}

const fn settlement_rank(status: LighterMarketStatus) -> u8 {
    match status {
        LighterMarketStatus::WaitingForSettlement => 1,
        LighterMarketStatus::InSettlement => 2,
        LighterMarketStatus::Settled => 3,
        LighterMarketStatus::Active
        | LighterMarketStatus::Inactive
        | LighterMarketStatus::Unknown => 0,
    }
}

fn unix_nanos_to_millis(ts: UnixNanos) -> i64 {
    (ts.as_u64() / 1_000_000) as i64
}

fn send_binary_option_status(
    sender: &EventSender<DataEvent>,
    instrument_id: InstrumentId,
    resolved: ResolvedBinaryOptionStatus,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) {
    let status = InstrumentStatus::new(
        instrument_id,
        resolved.action,
        ts_event,
        ts_init,
        resolved.reason.map(Ustr::from),
        None,
        resolved.is_trading,
        resolved.is_quoting,
        None,
    );

    if let Err(e) = sender.send(DataEvent::Data(Data::InstrumentStatus(status))) {
        log::error!("Failed to send Lighter binary option instrument status: {e}");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nautilus_model::identifiers::AccountId;
    use parking_lot::Mutex;
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::common::settlement::{
        BinaryOptionCloseBarrier, CloseBarrierRegistration, authorize_and_publish_close,
    };

    fn test_id() -> InstrumentId {
        InstrumentId::from("BTC-UPDOWN-1H-18954-BO.LIGHTER")
    }

    fn test_book_lifecycle(
        status: LighterMarketStatus,
        is_frozen: bool,
        settlement_price_ticks: Option<i32>,
    ) -> BinaryOptionBookLifecycle {
        BinaryOptionBookLifecycle {
            market_id: 18_954,
            status,
            is_frozen,
            start_ms: 1_000,
            end_ms: 2_000,
            price_decimals: 3,
            settlement_cap: 1_000,
            settlement_price_ticks,
            taker_delay_ms: None,
        }
    }

    fn test_stats(status: LighterMarketStatus, outcome: i32) -> LighterBinaryOptionMarketStats {
        LighterBinaryOptionMarketStats {
            symbol: Ustr::from("BTC-UPDOWN-1H"),
            market_id: 18_954,
            mid_price: None,
            best_ask_price: None,
            best_bid_price: None,
            last_trade_price: Decimal::ZERO,
            daily_base_token_volume: Decimal::ZERO,
            daily_quote_token_volume: Decimal::ZERO,
            daily_price_low: Decimal::ZERO,
            daily_price_high: Decimal::ZERO,
            daily_price_change: Decimal::ZERO,
            lifetime_quote_token_volume: Decimal::ZERO,
            lifetime_base_token_volume: None,
            open_interest: Decimal::ZERO,
            status,
            outcome,
        }
    }

    fn ms(v: u64) -> UnixNanos {
        UnixNanos::from(v * 1_000_000)
    }

    #[rstest]
    fn test_full_lifecycle_window_freeze_unfreeze_and_settlement_states() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Status, Some(18_954));
        lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Close, Some(18_954));

        // 1. Pre-open before start_ms.
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Active, false, None),
            ms(500),
            true,
        );

        let DataEvent::Data(Data::InstrumentStatus(s1)) = rx.try_recv().unwrap() else {
            panic!("expected pre-open status");
        };

        assert_eq!(s1.action, MarketStatusAction::PreOpen);
        assert_eq!(s1.reason, Some(Ustr::from("pre-open")));
        assert_eq!(s1.is_trading, Some(false));
        assert_eq!(s1.is_quoting, Some(false));

        // 2. Window opens at start_ms -> Trading.
        lifecycle.reconcile_windows(&sender, ms(1_000));

        let DataEvent::Data(Data::InstrumentStatus(s2)) = rx.try_recv().unwrap() else {
            panic!("expected trading status");
        };

        assert_eq!(s2.action, MarketStatusAction::Trading);
        assert_eq!(s2.reason, None);
        assert_eq!(s2.is_trading, Some(true));
        assert_eq!(s2.is_quoting, Some(true));

        // 3. Freeze -> Pause("frozen").
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Active, true, None),
            ms(1_200),
            true,
        );

        let DataEvent::Data(Data::InstrumentStatus(s3)) = rx.try_recv().unwrap() else {
            panic!("expected paused status");
        };

        assert_eq!(s3.action, MarketStatusAction::Pause);
        assert_eq!(s3.reason, Some(Ustr::from("frozen")));
        assert_eq!(s3.is_trading, Some(false));

        // 4. Unfreeze -> Trading again.
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Active, false, None),
            ms(1_400),
            true,
        );

        let DataEvent::Data(Data::InstrumentStatus(s4)) = rx.try_recv().unwrap() else {
            panic!("expected resumed trading status");
        };

        assert_eq!(s4.action, MarketStatusAction::Trading);
        assert_eq!(s4.reason, None);
        assert_eq!(s4.is_trading, Some(true));

        // 5. Window ends at end_ms -> Close("trading-window-ended"), NO InstrumentClose!
        lifecycle.reconcile_windows(&sender, ms(2_000));

        let DataEvent::Data(Data::InstrumentStatus(s5)) = rx.try_recv().unwrap() else {
            panic!("expected window-ended close status");
        };

        assert_eq!(s5.action, MarketStatusAction::Close);
        assert_eq!(s5.reason, Some(Ustr::from("trading-window-ended")));
        assert!(rx.try_recv().is_err());

        // 6. Provisional outcome + WaitingForSettlement via bo_market_stats -> Close("waiting-for-settlement"), NO InstrumentClose!
        assert_eq!(
            lifecycle.apply_market_stats(
                &sender,
                id,
                &test_stats(LighterMarketStatus::WaitingForSettlement, 1),
                2_100,
                ms(2_100),
            ),
            None,
        );

        let DataEvent::Data(Data::InstrumentStatus(s6)) = rx.try_recv().unwrap() else {
            panic!("expected waiting-for-settlement status");
        };

        assert_eq!(s6.action, MarketStatusAction::Close);
        assert_eq!(s6.reason, Some(Ustr::from("waiting-for-settlement")));
        assert!(rx.try_recv().is_err());

        // 7. InSettlement via bo_market_stats -> PostClose("in-settlement"), NO InstrumentClose!
        assert_eq!(
            lifecycle.apply_market_stats(
                &sender,
                id,
                &test_stats(LighterMarketStatus::InSettlement, 1),
                2_200,
                ms(2_200),
            ),
            None,
        );

        let DataEvent::Data(Data::InstrumentStatus(s7)) = rx.try_recv().unwrap() else {
            panic!("expected in-settlement status");
        };

        assert_eq!(s7.action, MarketStatusAction::PostClose);
        assert_eq!(s7.reason, Some(Ustr::from("in-settlement")));
        assert!(rx.try_recv().is_err());

        // 8. Settled via bo_market_stats -> NotAvailableForTrading("settled") + requests REST refresh; NO InstrumentClose yet!
        assert_eq!(
            lifecycle.apply_market_stats(
                &sender,
                id,
                &test_stats(LighterMarketStatus::Settled, 0),
                2_300,
                ms(2_300),
            ),
            Some(18_954),
        );

        let DataEvent::Data(Data::InstrumentStatus(s8)) = rx.try_recv().unwrap() else {
            panic!("expected settled status");
        };

        assert_eq!(s8.action, MarketStatusAction::NotAvailableForTrading);
        assert_eq!(s8.reason, Some(Ustr::from("settled")));
        assert!(rx.try_recv().is_err());

        // 9. REST event confirms continuous settlement_price=393 (0.393) with outcome=0 -> InstrumentClose emitted!
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Settled, false, Some(393)),
            ms(2_400),
            true,
        );

        let DataEvent::Data(Data::InstrumentClose(close)) = rx.try_recv().unwrap() else {
            panic!("expected InstrumentClose");
        };

        assert_eq!(close.instrument_id, id);
        assert_eq!(close.close_price.as_decimal(), dec!(0.393));
        assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_settled_close_waits_for_execution_barrier_authorization() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let barrier = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let _reg =
            CloseBarrierRegistration::new(sender.clone(), AccountId::from("LIGHTER-001"), &barrier);
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Close, Some(18_954));

        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Settled, false, Some(1_000)),
            ms(2_500),
            true,
        );
        // Held behind execution close barrier.
        assert!(rx.try_recv().is_err());

        assert!(
            authorize_and_publish_close(
                &sender,
                &barrier,
                InstrumentClose::new(
                    id,
                    Price::from("1.000"),
                    InstrumentCloseType::ContractExpired,
                    ms(2_500),
                    ms(2_500)
                ),
                0,
                0
            )
            .unwrap()
        );

        let DataEvent::Data(Data::InstrumentClose(close)) = rx.try_recv().unwrap() else {
            panic!("expected authorized InstrumentClose");
        };

        assert_eq!(close.close_price.as_decimal(), dec!(1.000));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::subscribed(true)]
    #[case::unsubscribed(false)]
    fn test_settlement_price_conflict_blocks_a_held_shared_close(#[case] subscribed: bool) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let first = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let second = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let _first =
            CloseBarrierRegistration::new(sender.clone(), AccountId::from("LIGHTER-001"), &first);
        let _second =
            CloseBarrierRegistration::new(sender.clone(), AccountId::from("LIGHTER-002"), &second);
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        let close = InstrumentClose::new(
            id,
            Price::from("0.393"),
            InstrumentCloseType::ContractExpired,
            ms(2_500),
            ms(2_500),
        );

        if subscribed {
            lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Close, Some(18_954));
            lifecycle.apply_book_lifecycle(
                &sender,
                id,
                test_book_lifecycle(LighterMarketStatus::Settled, false, Some(393)),
                ms(2_500),
                true,
            );
        }

        assert!(!authorize_and_publish_close(&sender, &first, close, 0, 0).unwrap());
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Settled, false, Some(160)),
            ms(2_600),
            true,
        );

        assert!(!first.lock().needs_reconciliation(id));
        assert!(!second.lock().needs_reconciliation(id));
        assert!(authorize_and_publish_close(&sender, &second, close, 0, 0).is_err());
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_subscription_ref_counting_and_rollback() {
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        let first =
            lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Status, Some(18_954));
        assert_eq!(first, Some((18_954, 1)));

        // Adding Close reuses the active bo_market_stats stream.
        assert_eq!(
            lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Close, Some(18_954)),
            None,
        );
        assert_eq!(lifecycle.subscribed_market_ids(), vec![18_954]);

        // Unsubscribing Status keeps Close active without dropping WS.
        assert_eq!(
            lifecycle.deactivate_subscription(id, BinaryOptionLifecycleKind::Status),
            None,
        );
        assert!(lifecycle.is_close_subscribed(&id));
        assert!(!lifecycle.is_status_subscribed(&id));

        // Unsubscribing Close releases the shared bo_market_stats stream.
        assert_eq!(
            lifecycle.deactivate_subscription(id, BinaryOptionLifecycleKind::Close),
            Some(18_954),
        );
        assert!(lifecycle.subscribed_market_ids().is_empty());

        // Rollback clears ws_subscribed for the matching generation so retry resubscribes.
        let retry =
            lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Status, Some(18_954));
        let (_, generation) = retry.expect("fresh subscription");
        lifecycle.rollback_ws_subscription(id, generation);
        assert_eq!(
            lifecycle.ensure_ws_subscription(id, 18_954),
            Some((18_954, generation)),
        );
    }

    #[rstest]
    #[case::discrete_no(0, dec!(0.000))]
    #[case::void_default(500, dec!(0.500))]
    #[case::discrete_yes(1_000, dec!(1.000))]
    fn test_settled_close_prices_for_zero_void_and_full_payout(
        #[case] ticks: i32,
        #[case] expected: Decimal,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Close, Some(18_954));
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Settled, false, Some(ticks)),
            ms(3_000),
            true,
        );

        let DataEvent::Data(Data::InstrumentClose(close)) = rx.try_recv().unwrap() else {
            panic!("expected InstrumentClose");
        };

        assert_eq!(close.close_price.as_decimal(), expected);
        assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
    }

    #[rstest]
    fn test_next_window_boundary_delay_tracks_start_and_end() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Active, false, None),
            ms(500),
            false,
        );
        // Unsubscribed markets do not schedule boundary wakeups.
        assert_eq!(lifecycle.next_window_boundary_delay(ms(500)), None);

        lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Status, Some(18_954));
        assert_eq!(
            lifecycle.next_window_boundary_delay(ms(500)),
            Some(Duration::from_millis(500)),
        );
        assert_eq!(
            lifecycle.next_window_boundary_delay(ms(1_250)),
            Some(Duration::from_millis(750)),
        );
        assert_eq!(lifecycle.next_window_boundary_delay(ms(2_000)), None);
    }

    #[tokio::test]
    async fn test_apply_market_stats_notifies_window_on_status_change() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Status, Some(18_954));
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Inactive, false, None),
            ms(1_100),
            true,
        );
        let _ = rx.try_recv();

        // Inactive past start_ms has no scheduled boundary.
        assert_eq!(lifecycle.next_window_boundary_delay(ms(1_100)), None);

        let notify = lifecycle.notify_handle();
        let notified = notify.notified();
        tokio::pin!(notified);
        // Drain any permit from initial apply_book_lifecycle.
        notified.as_mut().enable();
        let _ = tokio::time::timeout(Duration::from_millis(1), &mut notified).await;

        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        lifecycle.apply_market_stats(
            &sender,
            id,
            &test_stats(LighterMarketStatus::Active, 0),
            1_200,
            ms(1_200),
        );

        tokio::time::timeout(Duration::from_millis(100), notified)
            .await
            .expect("apply_market_stats must wake window_notify on status change");

        assert_eq!(
            lifecycle.next_window_boundary_delay(ms(1_200)),
            Some(Duration::from_millis(800)),
        );
    }

    #[rstest]
    fn test_update_from_book_does_not_regress_settled_status() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Status, Some(18_954));
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::InSettlement, false, None),
            ms(2_100),
            true,
        );
        let _ = rx.try_recv();

        // WebSocket delivers Settled while an older pre-settlement REST refresh is in flight.
        let refresh = lifecycle.apply_market_stats(
            &sender,
            id,
            &test_stats(LighterMarketStatus::Settled, 1),
            2_200,
            ms(2_200),
        );
        assert_eq!(refresh, Some(18_954));

        let DataEvent::Data(Data::InstrumentStatus(settled_status)) = rx.try_recv().unwrap() else {
            panic!("expected settled status");
        };

        assert_eq!(
            settled_status.action,
            MarketStatusAction::NotAvailableForTrading
        );
        assert_eq!(settled_status.reason, Some(Ustr::from("settled")));

        // Stale pre-settlement REST refresh must not regress Settled back to InSettlement or Active.
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::InSettlement, false, None),
            ms(2_250),
            true,
        );
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Active, false, None),
            ms(2_260),
            true,
        );
        assert!(
            rx.try_recv().is_err(),
            "stale pre-settlement REST refresh must not emit regressed status",
        );
    }

    #[rstest]
    fn test_claim_pending_ws_subscriptions_recovers_rolled_back_stream() {
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        let (market_id, generation) = lifecycle
            .activate_subscription(id, BinaryOptionLifecycleKind::Status, Some(18_954))
            .expect("initial subscribe");
        assert!(lifecycle.is_active_generation(&id, generation));
        assert!(lifecycle.claim_pending_ws_subscriptions().is_empty());

        // Failed WS subscribe rolls back ws_subscribed while keeping subscriber intent.
        lifecycle.rollback_ws_subscription(id, generation);
        assert!(!lifecycle.is_active_generation(&id, generation));

        let reclaimed = lifecycle.claim_pending_ws_subscriptions();
        assert_eq!(reclaimed, vec![(id, market_id, generation)]);
        assert!(lifecycle.is_active_generation(&id, generation));
        assert!(lifecycle.claim_pending_ws_subscriptions().is_empty());

        // Unsubscribe invalidates the generation.
        assert_eq!(
            lifecycle.deactivate_subscription(id, BinaryOptionLifecycleKind::Status),
            Some(market_id),
        );
        assert!(!lifecycle.is_active_generation(&id, generation));
    }

    #[rstest]
    fn test_try_publish_close_deduplicates_and_retries_after_barrier() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Close, Some(18_954));
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Settled, false, Some(1_000)),
            ms(3_000),
            true,
        );
        // Second call (e.g. concurrent close subscription replay or refresh) must not duplicate.
        let _ = lifecycle.emit_current_for_subscription(
            &sender,
            id,
            BinaryOptionLifecycleKind::Close,
            ms(3_001),
        );
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Settled, false, Some(1_000)),
            ms(3_002),
            true,
        );

        let DataEvent::Data(Data::InstrumentClose(close)) = rx.try_recv().unwrap() else {
            panic!("expected single InstrumentClose");
        };

        assert_eq!(close.close_price.as_decimal(), dec!(1.000));
        assert!(rx.try_recv().is_err(), "duplicate InstrumentClose emitted");
    }

    #[rstest]
    fn test_pre_settlement_rest_placeholder_does_not_confirm_close_after_ws_settled() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Close, Some(18_954));

        // Initial active REST book carries a placeholder settlement_price_ticks = Some(100).
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Active, false, Some(100)),
            ms(1_500),
            true,
        );
        assert!(rx.try_recv().is_err());

        // WebSocket reports Settled before the authoritative REST settled response arrives.
        let refresh = lifecycle.apply_market_stats(
            &sender,
            id,
            &test_stats(LighterMarketStatus::Settled, 1),
            2_100,
            ms(2_100),
        );
        assert_eq!(refresh, Some(18_954));
        assert!(rx.try_recv().is_err());

        // An in-flight pre-settlement REST refresh with placeholder ticks must NOT confirm close.
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::InSettlement, false, Some(100)),
            ms(2_150),
            true,
        );
        assert!(!lifecycle.has_confirmed_close(&id));
        assert!(rx.try_recv().is_err());

        // Authoritative REST Settled book confirms the real settlement_price (1.000).
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Settled, false, Some(1_000)),
            ms(2_200),
            true,
        );
        assert!(lifecycle.has_confirmed_close(&id));

        let DataEvent::Data(Data::InstrumentClose(close)) = rx.try_recv().unwrap() else {
            panic!("expected authoritative InstrumentClose");
        };

        assert_eq!(close.close_price.as_decimal(), dec!(1.000));
    }

    #[rstest]
    fn test_stale_inactive_rest_refresh_does_not_regress_ws_active_or_drop_expiry() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Status, Some(18_954));
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Inactive, false, None),
            ms(1_100),
            true,
        );
        let _ = rx.try_recv();

        // Capture epoch before WS activation (simulating an in-flight REST fetch).
        let stale_epoch = lifecycle.ws_status_epoch();

        // WebSocket activates the market.
        lifecycle.apply_market_stats(
            &sender,
            id,
            &test_stats(LighterMarketStatus::Active, 0),
            1_200,
            ms(1_200),
        );

        let DataEvent::Data(Data::InstrumentStatus(active_status)) = rx.try_recv().unwrap() else {
            panic!("expected Trading status");
        };

        assert_eq!(active_status.action, MarketStatusAction::Trading);

        // Older pre-open REST refresh carrying Inactive must not regress Active or drop end_ms.
        lifecycle.apply_book_lifecycle_at_epoch(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Inactive, false, None),
            ms(1_250),
            stale_epoch,
            true,
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(
            lifecycle.next_window_boundary_delay(ms(1_250)),
            Some(Duration::from_millis(750)),
        );

        // A genuinely newer WS deactivation transitions Active -> Inactive.
        lifecycle.apply_market_stats(
            &sender,
            id,
            &test_stats(LighterMarketStatus::Inactive, 0),
            1_300,
            ms(1_300),
        );

        let DataEvent::Data(Data::InstrumentStatus(inactive_ws)) = rx.try_recv().unwrap() else {
            panic!("expected NotAvailableForTrading on WS deactivation");
        };

        assert_eq!(
            inactive_ws.action,
            MarketStatusAction::NotAvailableForTrading
        );
        assert_eq!(inactive_ws.reason, Some(Ustr::from("inactive")));

        // Reactivate via WS, then confirm a fresh REST deactivation (started after WS) succeeds.
        lifecycle.apply_market_stats(
            &sender,
            id,
            &test_stats(LighterMarketStatus::Active, 0),
            1_350,
            ms(1_350),
        );
        let _ = rx.try_recv();

        let fresh_epoch = lifecycle.ws_status_epoch();
        lifecycle.apply_book_lifecycle_at_epoch(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Inactive, false, None),
            ms(1_400),
            fresh_epoch,
            true,
        );

        let DataEvent::Data(Data::InstrumentStatus(inactive_rest)) = rx.try_recv().unwrap() else {
            panic!("expected NotAvailableForTrading on fresh REST deactivation");
        };

        assert_eq!(
            inactive_rest.action,
            MarketStatusAction::NotAvailableForTrading
        );
        assert_eq!(inactive_rest.reason, Some(Ustr::from("inactive")));
    }

    #[rstest]
    fn test_register_pending_subscription_retains_market_id_for_recovery() {
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        lifecycle.register_pending_subscription(
            id,
            BinaryOptionLifecycleKind::Status,
            Some(18_954),
        );

        assert_eq!(lifecycle.subscribed_market_ids(), vec![18_954]);
        let reclaimed = lifecycle.claim_pending_ws_subscriptions();
        assert_eq!(reclaimed.len(), 1);
        assert_eq!(reclaimed[0].0, id);
        assert_eq!(reclaimed[0].1, 18_954);
    }

    #[rstest]
    fn test_older_refresh_timestamp_does_not_reopen_expired_trading_window() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let lifecycle = BinaryOptionLifecycle::new();
        let id = test_id();

        lifecycle.activate_subscription(id, BinaryOptionLifecycleKind::Status, Some(18_954));
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Active, false, None),
            ms(1_500),
            true,
        );
        let _ = rx.try_recv();

        // Timer expires the trading window at end_ms = 2_000.
        lifecycle.reconcile_windows(&sender, ms(2_000));

        let DataEvent::Data(Data::InstrumentStatus(closed_status)) = rx.try_recv().unwrap() else {
            panic!("expected trading-window-ended Close");
        };

        assert_eq!(closed_status.action, MarketStatusAction::Close);
        assert_eq!(
            closed_status.reason,
            Some(Ustr::from("trading-window-ended"))
        );

        // A concurrent REST refresh that sampled clock at 1_999 (before expiry) must not reopen.
        lifecycle.apply_book_lifecycle(
            &sender,
            id,
            test_book_lifecycle(LighterMarketStatus::Active, false, None),
            ms(1_999),
            true,
        );
        assert!(
            rx.try_recv().is_err(),
            "older refresh timestamp must not emit Trading after window expiry",
        );
    }

    #[cfg(all(feature = "simulation", madsim))]
    mod dst {
        use super::*;

        #[madsim::test]
        async fn settlement_probe_resumes_after_virtual_cooldown() {
            let lifecycle = BinaryOptionLifecycle::new();
            assert_eq!(lifecycle.try_begin_settlement_refresh(18_954), Some(true));
            lifecycle.finish_settlement_refresh(18_954, false);
            madsim::time::sleep(Duration::from_secs(59)).await;
            assert_eq!(lifecycle.try_begin_settlement_refresh(18_954), None);
            madsim::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(lifecycle.try_begin_settlement_refresh(18_954), Some(false));
        }
    }
}
