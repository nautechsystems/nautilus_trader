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

//! WebSocket market-message dispatch for the Polymarket data client.
//!
//! A book delta subscription keeps a local book from its first accepted
//! snapshot. On the unsequenced feed, Polymarket reports a match as same-timestamp
//! `price_change` messages that send the taker's resting remainder before removing the levels
//! it consumed, while every message's `best_bid` / `best_ask` already reflect
//! the completed match. A batch that leaves the local book crossed therefore
//! also deletes the levels beyond those prices, and the venue's later removals
//! delete nothing. A level that changes sides at the same price arrives as a
//! single update on the new side, so the stale level only shows as a lock; a
//! locked batch deletes beyond the reported top only when that top is coherent
//! and keeps the lock price on one side. Sequenced batches apply the reported
//! levels in wire order.
//!
//! For book-delta output, both modes enforce the retained timestamp mark.
//! A recovery snapshot can cover a withheld update by matching its non-empty hash.
//! Recovery cycles retain the mark. A reconnect or disconnect keeps the published timestamp while
//! a tick change awaits a replacement snapshot, and retains any accepted snapshot tick's timestamp.
//! Snapshots with a non-empty hash and complete inputs can be verified.
//! With `compute_effective_deltas` enabled, snapshots emit only the net diff against published
//! state; an empty diff emits nothing. A reseed requires a full snapshot. In effective mode,
//! best bid/ask events older than the maintained book are also ignored.
//!
//! Tick-size changes require a fresh baseline: the local order
//! book is dropped, incremental `price_change` deltas are gated through the
//! book sync tracker, and recovery requests a fresh snapshot to reseed the book
//! on the new tick grid. The quote arm of `price_change` stays open through the
//! gap because each payload carries `best_bid` / `best_ask` on the new grid;
//! `last_quotes` is preserved so sizes carry forward only at matching top prices. See
//! `docs/integrations/polymarket.md` for the full description.
//!
//! A rejected snapshot hash drops the comparison book and gates book deltas. Without an armed
//! snapshot deadline or running recovery, it starts recovery immediately; an armed deadline starts
//! recovery when it expires. During recovery, rejection fails the waiting replacement attempt so the
//! runner retries without waiting for that attempt's deadline. Rejected snapshot levels are not
//! parsed, applied, or emitted as a quote.

use std::{cell::RefCell, sync::Arc};

use ahash::{AHashMap, AHashSet};
use dashmap::DashMap;
use nautilus_common::{
    live::{
        dst::time::{Duration, Instant},
        sender::EventSender,
    },
    messages::DataEvent,
};
use nautilus_core::{AtomicMap, UnixNanos, time::AtomicTime};
use nautilus_live::task::TaskSpawner;
use nautilus_model::{
    data::{Data as NautilusData, OrderBookDeltas},
    enums::BookType,
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
};
use parking_lot::{Mutex, MutexGuard};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    book_changes::{
        comparison_book, emit_quote_if_changed, handle_best_bid_ask, handle_price_changes,
        is_crossed, publish_book_deltas,
    },
    effective_deltas::apply_snapshot_and_diff,
    instruments::{
        InstrumentUpdateState, TokenMeta, apply_live_instrument_locked, cache_instrument_unchecked,
    },
    new_market::handle_new_market,
    resolution::handle_market_resolution,
};
use crate::{
    book::{
        BookSequenceOutcome,
        integrity::{
            BookIntegrity, BookPosition, SnapshotRejection, invalid_book_price, prices_off_grid,
        },
    },
    common::parse::parse_decimal_exact,
    filters::InstrumentFilter,
    http::{gamma::PolymarketGammaHttpClient, parse::rebuild_instrument_with_tick_size},
    polybolt::PolymarketPolyBoltFeed,
    providers::extract_condition_id,
    resolve::{PendingResolution, ResolveContext, ResolveWatchlist, StrictResolvedMarket},
    websocket::{
        error::PolymarketWsError,
        messages::{
            MarketWsMessage, PolymarketBookLevel, PolymarketBookSnapshot, PolymarketTickSizeChange,
            PolymarketTrade, PolymarketWsMessage,
        },
        parse::{
            parse_book_snapshot, parse_quantity, parse_quote_from_snapshot, parse_timestamp_ms,
            parse_trade, verify_book_snapshot_hash,
        },
    },
};

pub(super) struct WsMessageContext {
    pub(super) clock: &'static AtomicTime,
    pub(super) data_sender: EventSender<DataEvent>,
    pub(super) instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    pub(super) instrument_update_state: Arc<Mutex<InstrumentUpdateState>>,
    pub(super) trade_id_suffixes: RefCell<AHashMap<u64, u32>>,
    pub(super) gamma_client: PolymarketGammaHttpClient,
    pub(super) clob_client: crate::http::clob::PolymarketClobPublicClient,
    pub(super) filters: Vec<Arc<dyn InstrumentFilter>>,
    pub(super) resolve_poll_watchlist: Arc<ResolveWatchlist>,
    pub(super) resolve_watch_apply_mutex: Arc<Mutex<()>>,
    pub(super) pending_resolutions: Arc<DashMap<String, PendingResolution>>,
    pub(super) deferred_resolutions: Arc<AtomicMap<InstrumentId, StrictResolvedMarket>>,
    pub(super) book_snapshot_timeout: Duration,
    pub(super) new_market_inflight_keys: Arc<DashMap<String, ()>>,
    pub(super) new_market_fetch_semaphore: Arc<tokio::sync::Semaphore>,
    pub(super) tasks: TaskSpawner,
    pub(super) polybolt_feed: PolymarketPolyBoltFeed,
    pub(super) new_market_filter: Option<Arc<dyn InstrumentFilter>>,
    pub(super) drop_quotes_missing_side: bool,
    pub(super) compute_effective_deltas: bool,
    pub(super) cancellation_token: CancellationToken,
    pub(super) subscriptions: super::subscriptions::DataSubscriptions,
}

// The lock releases before the caller dispatches, so no adapter state spans publication
pub(super) fn is_terminal_condition(ctx: &WsMessageContext, instrument_id: InstrumentId) -> bool {
    crate::providers::extract_condition_id(&instrument_id).is_ok_and(|condition_id| {
        ctx.pending_resolutions.contains_key(&condition_id)
            || ctx.subscriptions.is_condition_closed(&condition_id)
    })
}

impl WsMessageContext {
    pub(super) fn resolve_context(&self) -> ResolveContext {
        ResolveContext {
            subscriptions: self.subscriptions.clone(),
            clock: self.clock,
            data_sender: self.data_sender.clone(),
            instruments: self.instruments.clone(),
            watchlist: self.resolve_poll_watchlist.clone(),
            apply_mutex: self.resolve_watch_apply_mutex.clone(),
            pending_resolutions: self.pending_resolutions.clone(),
            deferred_resolutions: self.deferred_resolutions.clone(),
            cancellation_token: self.cancellation_token.clone(),
        }
    }
}

pub(super) fn handle_ws_message(message: PolymarketWsMessage, ctx: &WsMessageContext) {
    match message {
        PolymarketWsMessage::Market(market_msg) => {
            handle_market_message(market_msg, ctx);
        }
        PolymarketWsMessage::User(_) => {
            log::debug!("Ignoring user message on data client");
        }
        PolymarketWsMessage::Reconnected { shard_id } => {
            log::info!("Polymarket WS reconnected");

            if ctx.cancellation_token.is_cancelled() {
                log::debug!("Skipping PolyBolt recovery because data client is cancelling");
                return;
            }

            if ctx.polybolt_feed.needs_connection_recovery() {
                ctx.polybolt_feed
                    .request_reconcile(crate::polybolt::ReconcileReason::EnsureConnected);
            } else {
                log::debug!(
                    "Skipping PolyBolt recovery because PolyBolt connection is still healthy"
                );
            }

            handle_book_reconnect(ctx, shard_id);
        }
    }
}

/// Resets book state for instruments on the reconnected shard, reseeds the local books
/// from the replayed snapshots, and arms a recovery monitor for any that stay missing.
pub(super) fn handle_book_reconnect(ctx: &WsMessageContext, shard_id: Option<usize>) {
    let instrument_ids: Vec<InstrumentId> = match shard_id {
        Some(id) => {
            let tokens = ctx.subscriptions.ws_client.tokens_for_shard(id);
            if tokens.is_empty() {
                return;
            }

            tokens
                .iter()
                .filter_map(|token| {
                    ctx.subscriptions
                        .token_meta
                        .get(token)
                        .map(|meta| meta.instrument_id)
                })
                .collect()
        }
        None => ctx
            .subscriptions
            .active_delta_subs
            .iter()
            .map(|id| *id)
            .collect(),
    };

    let instrument_ids: Vec<InstrumentId> = instrument_ids
        .into_iter()
        .filter(|id| ctx.subscriptions.active_delta_subs.contains(id))
        .collect();

    if instrument_ids.is_empty() {
        return;
    }

    let mut integrity = ctx.subscriptions.book_integrity.lock();
    for instrument_id in &instrument_ids {
        if let Some(pending) = integrity
            .remove(instrument_id)
            .and_then(|state| state.retain_tick_check())
        {
            integrity.insert(*instrument_id, pending);
        }

        ctx.subscriptions.order_books.remove(instrument_id);
    }

    drop(integrity);

    let now = Instant::now();
    ctx.subscriptions.book_sync.reset_for_instruments(
        &ctx.subscriptions.active_delta_subs,
        &instrument_ids,
        now,
    );

    if ctx.book_snapshot_timeout.is_zero() {
        return;
    }

    let seeded = ctx.subscriptions.book_sync.seed_pending_snapshots(
        &ctx.subscriptions.active_delta_subs,
        &instrument_ids,
        ctx.book_snapshot_timeout,
        now,
    );

    if seeded > 0 {
        crate::book::recovery::spawn_recovery_monitor(
            ctx.subscriptions.book_sync.clone(),
            ctx.subscriptions.ws_client.clone(),
            ctx.subscriptions.active_delta_subs.clone(),
            ctx.instruments.clone(),
            instrument_ids,
            ctx.book_snapshot_timeout,
            &ctx.tasks,
        );
    }
}

/// Starts a recovery task for `instrument_id` if none is currently owned.
pub(super) fn start_book_recovery(ctx: &WsMessageContext, instrument_id: InstrumentId) {
    let token_id = ctx
        .instruments
        .load()
        .get(&instrument_id)
        .map(|instrument| instrument.raw_symbol().as_str().to_string());

    crate::book::recovery::start_recovery(
        instrument_id,
        token_id,
        &ctx.subscriptions.active_delta_subs,
        &ctx.subscriptions.book_sync,
        &ctx.subscriptions.ws_client,
        ctx.book_snapshot_timeout,
        &ctx.tasks,
    );
}

fn reject_book_snapshot(
    ctx: &WsMessageContext,
    instrument_id: InstrumentId,
    error: PolymarketWsError,
    reason: &str,
) {
    let outcome = ctx.subscriptions.book_sync.reject_snapshot_if_subscribed(
        &ctx.subscriptions.active_delta_subs,
        instrument_id,
        error,
        Instant::now(),
    );

    if outcome == BookSequenceOutcome::Recover {
        log::debug!("Resyncing book for {instrument_id} {reason}");
        start_book_recovery(ctx, instrument_id);
    }
}

pub(super) fn handle_market_message(message: MarketWsMessage, ctx: &WsMessageContext) {
    match message {
        MarketWsMessage::Book(snap) => handle_book_snapshot(&snap, ctx),
        MarketWsMessage::PriceChange(quotes) => handle_price_changes(&quotes, ctx),
        MarketWsMessage::LastTradePrice(trade) => handle_last_trade_price(&trade, ctx),
        MarketWsMessage::TickSizeChange(change) => handle_tick_size_change(&change, ctx),
        MarketWsMessage::NewMarket(nm) => handle_new_market(*nm, ctx),
        MarketWsMessage::MarketResolved(resolved) => handle_market_resolution(resolved, ctx),
        MarketWsMessage::BestBidAsk(bba) => handle_best_bid_ask(&bba, ctx),
    }
}

fn handle_book_snapshot(snap: &PolymarketBookSnapshot, ctx: &WsMessageContext) {
    let token_id = snap.asset_id;

    let Some(meta) = lookup_token_meta(ctx, token_id)
        .filter(|meta| !is_terminal_condition(ctx, meta.instrument_id))
    else {
        return;
    };

    let instrument_id = meta.instrument_id;
    let snapshot_tick = SnapshotTick::prepare(snap, ctx, instrument_id);
    let mut integrity = ctx.subscriptions.book_integrity.lock();
    if integrity
        .get(&instrument_id)
        .is_some_and(|state| state.is_retired_epoch(snap.epoch))
        || ctx
            .subscriptions
            .last_snapshot_ticks
            .get(&instrument_id)
            .is_some_and(|last| last.is_retired_epoch(snap.epoch))
    {
        return;
    }

    let ts_event = match parse_timestamp_ms(&snap.timestamp) {
        Ok(timestamp) => timestamp,
        Err(e) => {
            drop(integrity);
            log::error!("Failed to parse book snapshot timestamp: {e}");
            reject_book_snapshot(
                ctx,
                instrument_id,
                PolymarketWsError::InvalidSnapshot(e.to_string()),
                "after invalid snapshot timestamp",
            );
            return;
        }
    };

    let Some(meta) = ctx
        .subscriptions
        .token_meta
        .get(&token_id)
        .map(|meta| *meta)
    else {
        return;
    };

    let position = snap.epoch.zip(snap.seq);

    if reject_stale_book_snapshot(
        ctx,
        instrument_id,
        integrity.get(&instrument_id),
        position,
        ts_event,
    ) {
        return;
    }

    let mut state = if ctx.subscriptions.active_delta_subs.contains(&instrument_id) {
        Some(integrity.entry(instrument_id).or_default())
    } else {
        integrity.get_mut(&instrument_id)
    };

    if let Some(state) = state.as_mut()
        && let Some(book) = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .filter(|book| book.update_count > 0)
    {
        state.record_publication(book.ts_last);
    }

    let verify = || verify_book_snapshot_hash(snap, meta.min_order_size.as_deref(), meta.neg_risk);
    let mut verification = None;
    let book_gated = || {
        ctx.subscriptions.book_sync.book_gated(instrument_id)
            || !ctx
                .subscriptions
                .book_sync
                .has_accepted_snapshot(instrument_id)
    };
    let rejection = state
        .as_deref()
        .and_then(|state| {
            state.snapshot_rejection(
                snap,
                ts_event,
                position,
                || matches!(verification.insert(verify()), Ok(true)),
                book_gated,
            )
        })
        .or_else(|| {
            snapshot_tick
                .is_none()
                .then(|| ctx.subscriptions.last_snapshot_ticks.get(&instrument_id))
                .flatten()?
                .snapshot_rejection(snap, ts_event, position, || false, book_gated)
        });

    match rejection.filter(|_| !matches!(verification, Some(Err(_)))) {
        Some(SnapshotRejection::Stale) => {
            ctx.subscriptions
                .book_sync
                .reject_stale_snapshot_if_subscribed(
                    &ctx.subscriptions.active_delta_subs,
                    instrument_id,
                );
            return;
        }
        Some(SnapshotRejection::Recover(reason)) => {
            drop((integrity, snapshot_tick));
            reject_book_snapshot(
                ctx,
                instrument_id,
                PolymarketWsError::InvalidSnapshot(reason.into()),
                "after rejected snapshot",
            );
            return;
        }
        None => {}
    }

    let verified = match verification.unwrap_or_else(verify) {
        Ok(verified) => verified,
        Err(e) => {
            log::error!("Rejected book snapshot for {instrument_id}: {e}");

            if let Some(state) = state {
                state.rearm_tick_check();
                ctx.subscriptions.order_books.remove(&instrument_id);
            }

            drop((integrity, snapshot_tick));
            reject_book_snapshot(
                ctx,
                instrument_id,
                PolymarketWsError::InvalidSnapshot(e.to_string()),
                "after snapshot hash verification failure",
            );
            return;
        }
    };

    let ts_init = ctx.clock.get_time_ns();
    let corrected = snapshot_tick
        .as_ref()
        .and_then(|tick| tick.instrument.as_ref());
    let reseed = corrected.is_some();
    let meta = corrected.map_or(meta, TokenMeta::from_instrument);

    let tickless_position = position.filter(|_| snap.tick_size.is_none());

    if position.is_some()
        && snapshot_tick.is_none()
        && match snap.tick_size.as_deref() {
            Some(size) => validated_snapshot_tick(snap, size).is_none(),
            None => !valid_snapshot_levels(snap, meta),
        }
    {
        drop((integrity, snapshot_tick));
        reject_book_snapshot(
            ctx,
            instrument_id,
            PolymarketWsError::InvalidSnapshot("Invalid snapshot levels".to_string()),
            "after invalid snapshot levels",
        );
        return;
    }

    let committed = if ctx.subscriptions.active_delta_subs.contains(&instrument_id) {
        // Only a usable snapshot may complete recovery: parse and apply
        // first, then record. Recording an unusable snapshot would let
        // every replay mint a fresh episode and resubscribe forever.
        // A successful apply stages the new baseline instead of
        // committing it: the local book must not move until the
        // tracker accepts, or a rejected snapshot would desynchronize
        // later diffs from the consumer.
        let staged = stage_book_snapshot(snap, ctx, instrument_id, meta, reseed, ts_init);
        publish_snapshot_deltas(
            ctx,
            instrument_id,
            staged,
            snapshot_tick,
            ts_event,
            verified,
            position,
            state,
        )
    } else if (ctx.subscriptions.active_quote_subs.contains(&instrument_id)
        || ctx.subscriptions.active_trade_subs.contains(&instrument_id))
        && !(snap.epoch.is_some() && snap.seq.is_none())
        && (tickless_position.is_some()
            || snapshot_tick.is_some() && valid_snapshot_levels(snap, meta))
    {
        if let Some(snapshot_tick) = snapshot_tick {
            snapshot_tick.commit(ctx, instrument_id);
        } else if let Some(position) = tickless_position {
            ctx.subscriptions
                .last_snapshot_ticks
                .entry(instrument_id)
                .or_default()
                .record_snapshot_position(ts_event, position);
        }

        true
    } else {
        false
    };

    if ctx.subscriptions.active_quote_subs.contains(&instrument_id) && (!reseed || committed) {
        publish_snapshot_quote(snap, ctx, instrument_id, meta, ts_init);
    }
}

fn validated_snapshot_tick(
    snap: &PolymarketBookSnapshot,
    size: &str,
) -> Option<rust_decimal::Decimal> {
    let tick = parse_decimal_exact(size).ok()?;
    let prices = snap
        .bids
        .iter()
        .chain(&snap.asks)
        .map(|level| level.price.as_str());
    (!prices_off_grid(tick, prices) && crate::http::parse::tick_relative_price_bounds(tick).is_ok())
        .then_some(tick)
}

fn valid_snapshot_levels(snap: &PolymarketBookSnapshot, meta: TokenMeta) -> bool {
    let increment = rust_decimal::Decimal::new(1, u32::from(meta.price_precision));

    let price = |level: &PolymarketBookLevel| {
        let size = parse_quantity(&level.size, meta.size_precision).ok()?;
        parse_decimal_exact(&level.price)
            .ok()
            .filter(|price| size.is_positive() && !invalid_book_price(*price, increment))
    };

    let mut best_bid = None;

    for bid in &snap.bids {
        let Some(bid) = price(bid) else {
            return false;
        };

        best_bid = best_bid.max(Some(bid));
    }

    snap.asks
        .iter()
        .all(|ask| price(ask).is_some_and(|ask| best_bid.is_none_or(|bid| bid <= ask)))
}

// Holds the instrument update locks, which must be acquired before `book_integrity`.
struct SnapshotTick<'a> {
    _terminal: Option<MutexGuard<'a, AHashSet<String>>>,
    update_state: MutexGuard<'a, InstrumentUpdateState>,
    instrument: Option<InstrumentAny>,
    tick: rust_decimal::Decimal,
    ts_event: UnixNanos,
    position: Option<BookPosition>,
}

impl<'a> SnapshotTick<'a> {
    fn prepare(
        snap: &PolymarketBookSnapshot,
        ctx: &'a WsMessageContext,
        instrument_id: InstrumentId,
    ) -> Option<Self> {
        let tick_size = snap.tick_size.as_deref()?;
        let tick = validated_snapshot_tick(snap, tick_size)?;
        let ts_event = parse_timestamp_ms(&snap.timestamp).ok()?;
        let position = snap.epoch.zip(snap.seq);

        let update_state = ctx.instrument_update_state.lock();
        if update_state.retired || update_state.contains_live_tick(&snap.asset_id) {
            return None;
        }

        let instruments = ctx.instruments.load();
        let current = instruments.get(&instrument_id)?;

        if ctx
            .subscriptions
            .last_snapshot_ticks
            .get(&instrument_id)
            .is_some_and(|last| last.rejects_snapshot_tick(tick, ts_event, snap.epoch, position))
        {
            return None;
        }

        let terminal = ctx.subscriptions.lock_closed_conditions();
        if extract_condition_id(&instrument_id).is_ok_and(|id| terminal.contains(&id)) {
            return None;
        }

        let instrument = (current.price_increment().as_decimal() != tick)
            .then(|| {
                rebuild_instrument_with_tick_size(
                    current,
                    tick_size,
                    ts_event,
                    ctx.clock.get_time_ns(),
                )
            })
            .transpose()
            .ok()?;

        Some(Self {
            update_state,
            _terminal: instrument.is_some().then_some(terminal),
            instrument,
            tick,
            ts_event,
            position,
        })
    }

    fn commit(mut self, ctx: &WsMessageContext, instrument_id: InstrumentId) {
        ctx.subscriptions
            .last_snapshot_ticks
            .entry(instrument_id)
            .or_default()
            .record_snapshot_tick(self.tick, self.ts_event, self.position);

        let Some(instrument) = self.instrument else {
            return;
        };

        // A pending CLOB check would reset the book that this snapshot reseeds
        self.update_state
            .disagreements
            .remove(&instrument.raw_symbol().inner());
        cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &instrument);

        if let Err(e) = ctx.data_sender.send(DataEvent::Data(instrument.into())) {
            log::error!("Failed to emit instrument {instrument_id} with snapshot tick: {e}");
        }
    }
}

fn reject_stale_book_snapshot(
    ctx: &WsMessageContext,
    instrument_id: InstrumentId,
    state: Option<&BookIntegrity>,
    position: Option<BookPosition>,
    ts_event: UnixNanos,
) -> bool {
    let older_position = state.is_some_and(|state| state.is_stale_position(position));
    let older_timestamp = ctx
        .subscriptions
        .order_books
        .get(&instrument_id)
        .is_some_and(|book| ts_event < book.ts_last);

    if !older_position && !older_timestamp {
        return false;
    }

    log::debug!("Ignoring stale book snapshot for {instrument_id} at {ts_event}");

    if state.is_some_and(BookIntegrity::uses_sequence) {
        ctx.subscriptions
            .book_sync
            .reject_stale_snapshot_if_subscribed(
                &ctx.subscriptions.active_delta_subs,
                instrument_id,
            );
    }

    true
}

fn stage_book_snapshot(
    snap: &PolymarketBookSnapshot,
    ctx: &WsMessageContext,
    instrument_id: InstrumentId,
    meta: TokenMeta,
    reseed: bool,
    ts_init: UnixNanos,
) -> Option<(Option<OrderBookDeltas>, OrderBook)> {
    if snap.epoch.is_some() && snap.seq.is_none() {
        log::warn!("Book snapshot for {instrument_id} has an epoch without a sequence");
        return None;
    }

    let deltas = match parse_book_snapshot(
        snap,
        instrument_id,
        meta.price_precision,
        meta.size_precision,
        ts_init,
    ) {
        Ok(deltas) => deltas,
        Err(e) => {
            log::error!("Failed to parse book snapshot for {instrument_id}: {e}");
            return None;
        }
    };

    let staged = if let Some(book) =
        comparison_book(ctx, instrument_id).filter(|book| !reseed && book.update_count > 0)
    {
        let mut scratch = book.clone();
        drop(book);

        apply_snapshot_and_diff(&mut scratch, &deltas).map(|effective| (effective, scratch))
    } else {
        let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
        book.apply_deltas(&deltas).map(|()| (Some(deltas), book))
    };

    match staged {
        Ok(staged) => Some(staged),
        Err(e) => {
            log::error!("Failed to apply book snapshot for {instrument_id}: {e}");
            None
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn publish_snapshot_deltas(
    ctx: &WsMessageContext,
    instrument_id: InstrumentId,
    staged: Option<(Option<OrderBookDeltas>, OrderBook)>,
    snapshot_tick: Option<SnapshotTick>,
    ts_event: UnixNanos,
    verified: bool,
    position: Option<BookPosition>,
    mut state: Option<&mut BookIntegrity>,
) -> bool {
    let Some((emit, baseline)) = staged.filter(|(_, book)| !is_crossed(book)) else {
        drop(snapshot_tick);
        // An unusable snapshot leaves the book gated inside the current episode
        reject_book_snapshot(
            ctx,
            instrument_id,
            PolymarketWsError::InvalidSnapshot("Book snapshot could not be applied".to_string()),
            "after snapshot application failure",
        );
        return false;
    };

    // An obsolete snapshot cannot seed the book or emit deltas while a send is in flight.
    // Non-reseed quotes use an independent subscription and are handled by the caller.
    if !ctx.subscriptions.book_sync.record_snapshot_if_subscribed(
        &ctx.subscriptions.active_delta_subs,
        instrument_id,
        Instant::now(),
    ) {
        return false;
    }

    if let Some(snapshot_tick) = snapshot_tick {
        snapshot_tick.commit(ctx, instrument_id);
    }

    ctx.subscriptions
        .order_books
        .insert(instrument_id, baseline);

    if let Some(state) = state.as_mut() {
        state.accept_snapshot(ts_event, verified, position);

        if let Some(mut last) = ctx
            .subscriptions
            .last_snapshot_ticks
            .get_mut(&instrument_id)
        {
            last.preserve_publishers(state);

            if let Some(position) = position {
                last.record_snapshot_position(ts_event, position);
            }
        }
    }

    if let Some(deltas) = emit {
        publish_book_deltas(&ctx.data_sender, deltas, state);
    }

    true
}

fn publish_snapshot_quote(
    snap: &PolymarketBookSnapshot,
    ctx: &WsMessageContext,
    instrument_id: InstrumentId,
    meta: TokenMeta,
    ts_init: UnixNanos,
) {
    let price_increment = {
        let instruments = ctx.instruments.load();

        let Some(instrument) = instruments.get(&instrument_id) else {
            log::error!("No instrument for {instrument_id}");
            return;
        };

        instrument.price_increment()
    };

    match parse_quote_from_snapshot(
        snap,
        instrument_id,
        meta.price_precision,
        meta.size_precision,
        price_increment,
        ctx.drop_quotes_missing_side,
        ts_init,
    ) {
        Ok(Some(quote)) => emit_quote_if_changed(ctx, instrument_id, quote, true),
        Ok(None) => {}
        Err(e) => log::error!("Failed to parse quote from snapshot: {e}"),
    }
}

fn handle_last_trade_price(trade: &PolymarketTrade, ctx: &WsMessageContext) {
    let token_id = trade.asset_id;

    let Some(meta) = lookup_token_meta(ctx, token_id) else {
        return;
    };

    let instrument_id = meta.instrument_id;
    if is_terminal_condition(ctx, instrument_id) {
        return;
    }

    if ctx.subscriptions.active_trade_subs.contains(&instrument_id) {
        let ts_init = ctx.clock.get_time_ns();

        let result = parse_trade(
            trade,
            instrument_id,
            meta.price_precision,
            meta.size_precision,
            &mut ctx.trade_id_suffixes.borrow_mut(),
            ts_init,
        );

        match result {
            Ok(tick) => {
                if let Err(e) = ctx
                    .data_sender
                    .send(DataEvent::Data(NautilusData::Trade(tick)))
                {
                    log::error!("Failed to emit trade tick: {e}");
                }
            }
            Err(e) => log::error!("Failed to parse trade tick: {e}"),
        }
    }
}

fn handle_tick_size_change(change: &PolymarketTickSizeChange, ctx: &WsMessageContext) {
    let token_id = change.asset_id;
    let tick_size: rust_decimal::Decimal = match change.new_tick_size.parse() {
        Ok(d) => d,
        Err(e) => {
            log::error!(
                "Failed to parse new tick size '{}': {e}",
                change.new_tick_size
            );
            return;
        }
    };

    let ts_event = match parse_timestamp_ms(&change.timestamp) {
        Ok(ts) => ts,
        Err(e) => {
            log::error!("Failed to parse tick size change timestamp: {e}");
            return;
        }
    };

    if let Err(e) = crate::http::parse::tick_relative_price_bounds(tick_size) {
        log::error!("Invalid tick size '{}': {e}", change.new_tick_size);
        return;
    }

    let mut update_state = ctx.instrument_update_state.lock();
    let meta = ctx
        .subscriptions
        .token_meta
        .get(&token_id)
        .map(|meta| *meta);

    if update_state.is_stale_tick(&token_id, ts_event)
        || meta.is_some_and(|meta| {
            ctx.subscriptions
                .last_snapshot_ticks
                .get(&meta.instrument_id)
                .is_some_and(|last| last.is_stale(ts_event))
        })
    {
        log::debug!(
            "Ignoring stale tick size change for {} at {}",
            change.asset_id,
            change.timestamp,
        );
        return;
    }

    if meta.is_some_and(|meta| is_terminal_condition(ctx, meta.instrument_id)) {
        return;
    }

    update_state.record_live_tick(token_id, tick_size, ts_event);

    let Some(meta) = meta else {
        log::debug!("Recorded tick size change before instrument load for {token_id}");
        return;
    };

    let Some(current) = ctx.instruments.get_cloned(&meta.instrument_id) else {
        return;
    };

    // A newer duplicate still advances live provenance for stale-event rejection.
    if current.price_increment().as_decimal() == tick_size {
        log::debug!(
            "Ignoring duplicate tick size change for {}: {} -> {}",
            change.asset_id,
            change.old_tick_size,
            change.new_tick_size,
        );
        return;
    }

    log::debug!(
        "Tick size changed for {}: {} -> {}",
        change.asset_id,
        change.old_tick_size,
        change.new_tick_size
    );

    let ts_init = ctx.clock.get_time_ns();
    let rebuilt =
        match rebuild_instrument_with_tick_size(&current, &change.new_tick_size, ts_event, ts_init)
        {
            Ok(instrument) => instrument,
            Err(e) => {
                log::error!("Failed to rebuild instrument for tick size change: {e}");
                return;
            }
        };

    if !apply_live_instrument_locked(
        &ctx.subscriptions.closed_condition_ids,
        &update_state,
        &ctx.instruments,
        &ctx.subscriptions.token_meta,
        &rebuilt,
        |instrument| {
            if let Err(e) = ctx
                .data_sender
                .send(DataEvent::Data(instrument.clone().into()))
            {
                log::error!("Failed to emit rebuilt instrument: {e}");
            }
        },
    ) {
        return;
    }

    drop(update_state);

    ctx.subscriptions.reset_tick_book(
        meta.instrument_id,
        token_id.as_str(),
        BookIntegrity::expect_tick(tick_size, ts_event),
        ctx.book_snapshot_timeout,
        &ctx.tasks,
        ctx.subscriptions.book_integrity.lock(),
    );
}

pub(super) fn lookup_token_meta(ctx: &WsMessageContext, token_id: Ustr) -> Option<TokenMeta> {
    let meta = ctx
        .subscriptions
        .token_meta
        .get(&token_id)
        .map(|meta| *meta);

    if meta.is_none() {
        log::debug!("No instrument for token_id {token_id}");
    }

    meta
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        num::NonZeroUsize,
        sync::atomic::Ordering,
        time::{Duration, Duration as StdDuration},
    };

    use ahash::AHashSet;
    use axum::{
        Router,
        extract::{
            State,
            ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade},
        },
        routing::get,
    };
    use futures_util::StreamExt;
    use indexmap::IndexMap;
    use nautilus_common::{
        clients::DataClient,
        live::dst::time::Instant,
        messages::{
            DataResponse,
            data::{
                RequestBookSnapshot, RequestInstrument, RequestTrades, SubscribeBookDeltas,
                SubscribeInstrumentStatus, SubscribeQuotes,
            },
        },
        testing::wait_until_async,
    };
    use nautilus_core::{Params, UUID4, UnixNanos};
    use nautilus_live::book::recovery::BookRecoveryOutcome;
    use nautilus_model::{
        data::{BookOrder, DataType, OrderBookDelta, QuoteTick},
        enums::{AggressorSide, BookAction, OrderSide, RecordFlag},
        identifiers::InstrumentId,
        types::{Price, Quantity},
    };
    use nautilus_network::websocket::TransportBackend;
    use nautilus_testkit::events::collect_data_events_until_response;
    use rstest::rstest;
    use serde_json::{Value, from_str};
    use ustr::Ustr;

    use super::{
        super::{
            SubscriptionKind,
            instruments::{apply_live_instrument, cache_instrument_unchecked},
            test_fixtures::*,
        },
        *,
    };
    use crate::{
        common::{consts::POLYMARKET_VENUE, enums::PolymarketOrderSide},
        filters::market_closed,
        websocket::messages::{
            PolymarketBookSnapshot, PolymarketQuote, PolymarketQuotes, PolymarketTrade,
        },
    };

    #[derive(Clone, Default)]
    struct PolyBoltTestServerState {
        received_payloads: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
    }

    async fn handle_polybolt_socket(mut socket: WebSocket, state: PolyBoltTestServerState) {
        while let Some(result) = socket.next().await {
            let Ok(message) = result else { break };
            match message {
                AxumWsMessage::Text(text) => {
                    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };

                    state
                        .received_payloads
                        .lock()
                        .await
                        .push(crate::polybolt::testing::recorded_payload(&payload));

                    for reply in crate::polybolt::testing::mock_replies(&payload) {
                        if socket
                            .send(AxumWsMessage::Text(reply.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                AxumWsMessage::Ping(data) => {
                    if socket.send(AxumWsMessage::Pong(data)).await.is_err() {
                        break;
                    }
                }
                AxumWsMessage::Close(_) => break,
                _ => {}
            }
        }
    }

    async fn handle_polybolt_upgrade(
        ws: WebSocketUpgrade,
        State(state): State<PolyBoltTestServerState>,
    ) -> axum::response::Response {
        ws.on_upgrade(move |socket| handle_polybolt_socket(socket, state))
    }

    async fn start_polybolt_test_server(state: PolyBoltTestServerState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind PolyBolt test server");
        let addr = listener.local_addr().expect("local_addr");
        let router = Router::new()
            .route("/polybolt", get(handle_polybolt_upgrade))
            .with_state(state);

        tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("PolyBolt test server failed");
        });

        addr
    }

    #[derive(Clone, Copy, Debug)]
    enum ExpiredPath {
        Quotes,
        BookSnapshot,
        Trades,
    }

    #[rstest]
    #[tokio::test]
    async fn terminal_condition_drops_queued_market_data_dispatch() {
        let state = ScriptedAutoLoadServerState::new(vec![], vec![]);
        let addr = start_scripted_auto_load_test_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        let instrument_id = instrument.id();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );
        client.subscriptions.active_delta_subs.insert(instrument_id);
        client
            .subscriptions
            .closed_condition_ids
            .lock()
            .insert(TEST_CONDITION_ID.to_string());
        let ctx = make_client_ws_ctx(&client);

        handle_market_message(
            make_price_change(
                TEST_CONDITION_ID,
                instrument.raw_symbol().as_str(),
                "0.45",
                "20",
            ),
            &ctx,
        );

        assert!(ctx.subscriptions.order_books.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn queued_reconciliation_cannot_subscribe_terminal_condition() {
        let state = ScriptedAutoLoadServerState::new(vec![], vec![]);
        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, _data_rx) = create_test_client(addr);
        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        let instrument_id = instrument.id();
        let token_id = Ustr::from(instrument.raw_symbol().as_str());
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );
        client.subscriptions.active_quote_subs.insert(instrument_id);

        let guard = client.subscriptions.ws_sub_mutex.lock().await;
        client.sync_ws_subscription(instrument_id);
        client
            .subscriptions
            .closed_condition_ids
            .lock()
            .insert(TEST_CONDITION_ID.to_string());
        drop(guard);

        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(!client.subscriptions.ws_open_tokens.contains(&token_id));
        assert!(state.market_payloads.lock().await.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn gamma_refresh_retains_cached_tick_until_websocket_book_recovery() {
        let mut market = gamma_market_recheck_fixture_value();
        let replies = [0.01, 0.001].map(|tick| {
            market["orderPriceMinTickSize"] = serde_json::json!(tick);
            ScriptedAutoLoadReply::ok(serde_json::json!([market]))
        });

        let addr = start_scripted_auto_load_test_server(ScriptedAutoLoadServerState::new(
            replies.into(),
            vec![],
        ))
        .await;
        let (client, mut rx) = create_test_client(addr);
        let mut ctx = make_client_ws_ctx(&client);
        ctx.compute_effective_deltas = true;
        let id = fixture_yes_instrument_id();
        assert!(!client.instruments.load().contains_key(&id));

        for initial_load in [true, false] {
            let request_id = UUID4::new();
            client
                .request_instrument(RequestInstrument::new(
                    id,
                    None,
                    None,
                    Some(client.client_id),
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
            let events =
                collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3))
                    .await;

            let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last()
            else {
                panic!("expected instrument response");
            };

            assert_eq!(response.data.price_increment(), Price::from("0.01"));
            assert_eq!(
                client.instruments.load()[&id].price_increment(),
                Price::from("0.01")
            );

            if initial_load {
                ctx.subscriptions.active_delta_subs.insert(id);
                let snapshot = make_snapshot(
                    TEST_CONDITION_ID,
                    TEST_TOKEN_ID_YES,
                    &[("0.50", "10"), ("0.54", "5"), ("0.56", "8"), ("0.59", "12")],
                );
                handle_market_message(snapshot, &ctx);

                while rx.try_recv().is_ok() {}
            }

            assert!(ctx.subscriptions.order_books.contains_key(&id));
            assert!(!ctx.subscriptions.book_sync.book_gated(id));
        }

        let timeout = StdDuration::from_secs(3);
        assert_eq!(
            ctx.subscriptions.book_sync.seed_pending_snapshots(
                &ctx.subscriptions.active_delta_subs,
                &[id],
                timeout,
                Instant::now(),
            ),
            1
        );
        handle_market_message(
            make_tick_change(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, "0.01", "0.001"),
            &ctx,
        );

        let DataEvent::Data(NautilusData::Instrument(updated)) = rx.try_recv().unwrap() else {
            panic!("expected instrument update");
        };

        assert_eq!(updated.id(), id);
        assert_eq!(updated.price_increment(), Price::from("0.001"));
        assert_eq!(
            client.instruments.load()[&id].price_increment(),
            updated.price_increment()
        );
        assert!(!ctx.subscriptions.order_books.contains_key(&id));
        assert!(ctx.subscriptions.book_sync.book_gated(id));

        for (tick, accepted) in [("0.01", false), ("0.001", true)] {
            let MarketWsMessage::Book(mut snapshot) = make_snapshot(
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                &[("0.50", "10"), ("0.54", "5"), ("0.56", "8"), ("0.59", "12")],
            ) else {
                panic!("expected snapshot");
            };

            snapshot.tick_size = Some(tick.to_owned());
            handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
            assert_eq!(ctx.subscriptions.order_books.contains_key(&id), accepted);
            assert_eq!(ctx.subscriptions.book_sync.book_gated(id), !accepted);
        }
    }

    #[rstest]
    #[tokio::test]
    async fn handle_reconnected_does_not_replay_polybolt_when_polybolt_is_healthy() {
        let state = PolyBoltTestServerState::default();
        let addr = start_polybolt_test_server(state.clone()).await;
        let (mut ctx, _data_rx) = make_ws_ctx();

        ctx.polybolt_feed = crate::polybolt::PolymarketPolyBoltFeed::new(
            format!("ws://{addr}/polybolt"),
            TransportBackend::default(),
            ctx.clock,
            ctx.data_sender.clone(),
        );

        ctx.polybolt_feed
            .track_subscribe(DataType::new(
                "PolymarketCryptoPrice",
                Some({
                    Params::new(
                        [("symbol".to_string(), Value::String("btcusd".to_string()))].into(),
                    )
                }),
                None,
            ))
            .expect("track PolyBolt subscribe");

        ctx.polybolt_feed
            .connect()
            .await
            .expect("connect PolyBolt feed");

        wait_until_async(
            || {
                let state = state.clone();
                async move {
                    state
                        .received_payloads
                        .lock()
                        .await
                        .iter()
                        .any(|payload| payload["op"] == "subscribe")
                }
            },
            Duration::from_secs(2),
        )
        .await;

        state.received_payloads.lock().await.clear();

        handle_ws_message(PolymarketWsMessage::Reconnected { shard_id: None }, &ctx);
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert!(
            state.received_payloads.lock().await.is_empty(),
            "healthy PolyBolt connection should not replay subscriptions on main WS reconnect",
        );
        ctx.polybolt_feed
            .disconnect()
            .await
            .expect("disconnect PolyBolt feed");
    }

    #[rstest]
    #[tokio::test]
    async fn handle_reconnected_recovers_polybolt_when_retained_subscriptions_are_missing() {
        let state = PolyBoltTestServerState::default();
        let addr = start_polybolt_test_server(state.clone()).await;
        let (mut ctx, _data_rx) = make_ws_ctx();

        ctx.polybolt_feed = crate::polybolt::PolymarketPolyBoltFeed::new(
            format!("ws://{addr}/polybolt"),
            TransportBackend::default(),
            ctx.clock,
            ctx.data_sender.clone(),
        );

        ctx.polybolt_feed
            .track_subscribe(DataType::new(
                "PolymarketCryptoPrice",
                Some({
                    Params::new(
                        [("symbol".to_string(), Value::String("btcusd".to_string()))].into(),
                    )
                }),
                None,
            ))
            .expect("track PolyBolt subscribe");

        handle_ws_message(PolymarketWsMessage::Reconnected { shard_id: None }, &ctx);

        wait_until_async(
            || {
                let state = state.clone();
                async move {
                    state
                        .received_payloads
                        .lock()
                        .await
                        .iter()
                        .any(|payload| payload["op"] == "subscribe")
                }
            },
            Duration::from_secs(2),
        )
        .await;

        let payloads = state.received_payloads.lock().await.clone();
        let replay = payloads.last().expect("recovery payload");
        assert_eq!(replay["op"].as_str(), Some("subscribe"));
        ctx.polybolt_feed
            .disconnect()
            .await
            .expect("disconnect PolyBolt feed");
    }

    #[rstest]
    #[tokio::test]
    async fn handle_reconnected_does_not_trigger_polybolt_recovery_after_cancellation() {
        let state = PolyBoltTestServerState::default();
        let addr = start_polybolt_test_server(state.clone()).await;
        let (mut ctx, _data_rx) = make_ws_ctx();

        ctx.polybolt_feed = crate::polybolt::PolymarketPolyBoltFeed::new(
            format!("ws://{addr}/polybolt"),
            TransportBackend::default(),
            ctx.clock,
            ctx.data_sender.clone(),
        );

        ctx.polybolt_feed
            .track_subscribe(DataType::new(
                "PolymarketCryptoPrice",
                Some({
                    Params::new(
                        [("symbol".to_string(), Value::String("btcusd".to_string()))].into(),
                    )
                }),
                None,
            ))
            .expect("track PolyBolt subscribe");

        ctx.cancellation_token.cancel();
        handle_ws_message(PolymarketWsMessage::Reconnected { shard_id: None }, &ctx);
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert!(state.received_payloads.lock().await.is_empty());
    }

    #[rstest]
    #[case::subscribed(true, false)]
    #[case::unsubscribed(false, false)]
    #[case::resolved(true, true)]
    fn last_trade_dispatch_requires_active_open_subscription(
        #[case] subscribed: bool,
        #[case] resolved: bool,
    ) {
        let (mut ctx, mut data_rx) = make_ws_ctx();
        let ts_init = UnixNanos::from(1_703_875_202_123_456_789);
        ctx.clock = Box::leak(Box::new(AtomicTime::new(false, ts_init)));

        let trade: PolymarketTrade =
            serde_json::from_str(include_str!("../../test_data/ws_last_trade.json")).unwrap();
        let mut instrument = stub_instrument(
            trade.asset_id.as_str(),
            Price::from("0.0001"),
            Quantity::from("0.000001"),
        );

        let InstrumentAny::BinaryOption(binary) = &mut instrument else {
            panic!("expected binary option");
        };

        binary.id = InstrumentId::from(format!("{}-{}.POLYMARKET", trade.market, trade.asset_id));
        cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &instrument);
        if subscribed {
            ctx.subscriptions.active_trade_subs.insert(instrument.id());
        }

        if resolved {
            ctx.subscriptions
                .closed_condition_ids
                .lock()
                .insert(trade.market.to_string());
        }

        let mut intervening = trade.clone();
        intervening.timestamp = "1703875202001".to_string();
        handle_market_message(MarketWsMessage::LastTradePrice(trade.clone()), &ctx);
        handle_market_message(MarketWsMessage::LastTradePrice(intervening), &ctx);
        handle_market_message(MarketWsMessage::LastTradePrice(trade), &ctx);
        let events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        if !subscribed || resolved {
            assert!(events.is_empty());
            return;
        }

        let expected = [
            ("9571b9f1372edac4-0", 1_703_875_202_000_000_000),
            ("9571baf1372edc77-0", 1_703_875_202_001_000_000),
            ("9571b9f1372edac4-1", 1_703_875_202_000_000_000),
        ];

        assert_eq!(events.len(), expected.len());

        for (event, (trade_id, ts_event)) in events.iter().zip(expected) {
            let DataEvent::Data(NautilusData::Trade(tick)) = event else {
                panic!("expected a trade tick");
            };

            assert_eq!(tick.instrument_id, instrument.id());
            assert_eq!(tick.price, Price::from("0.5100"));
            assert_eq!(tick.price.precision, 4);
            assert_eq!(tick.size, Quantity::from("25.000000"));
            assert_eq!(tick.size.precision, 6);
            assert_eq!(tick.aggressor_side, AggressorSide::Buy);
            assert_eq!(tick.trade_id.as_str(), trade_id);
            assert_eq!(tick.ts_event, UnixNanos::from(ts_event));
            assert_eq!(tick.ts_init, ts_init);
        }
    }

    // The venue ignores a duplicate subscribe, so a token quotes already hold needs a cycle to
    // send the delta subscription its `book`.
    #[rstest]
    #[case::back_to_back(true, false)]
    #[tokio::test]
    async fn book_delta_subscription_cycles_only_an_open_token(
        #[case] quotes_first: bool,
        #[case] quotes_settled: bool,
    ) {
        let state = TestServerState::default();
        let addr = start_mock_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        let instrument_id = instrument.id();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );

        let payload_count = |count: usize| {
            let state = state.clone();
            async move { state.market_payloads.lock().await.len() == count }
        };

        // Keep the quote task queued until both subscription intents are registered
        let ws_sub_mutex = client.subscriptions.ws_sub_mutex.clone();
        let guard = if quotes_first && !quotes_settled {
            Some(ws_sub_mutex.lock().await)
        } else {
            None
        };

        if quotes_first {
            client
                .subscribe_quotes(SubscribeQuotes::new(
                    instrument_id,
                    Some(client.client_id),
                    Some(*POLYMARKET_VENUE),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("subscribe quotes");
        }

        if quotes_settled {
            wait_until_async(|| payload_count(1), StdDuration::from_secs(3)).await;
        }

        client
            .subscribe_book_deltas(SubscribeBookDeltas::new(
                instrument_id,
                BookType::L2_MBP,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                true,
                None,
                None,
            ))
            .expect("subscribe book deltas");

        drop(guard);

        let expected_count = if quotes_settled { 3 } else { 1 };
        wait_until_async(|| payload_count(expected_count), StdDuration::from_secs(3)).await;

        // Quiet period: a fresh or back-to-back subscription must not also cycle its token
        tokio::time::sleep(StdDuration::from_millis(200)).await;
        let payloads = state.market_payloads.lock().await.clone();
        client
            .ws_client
            .disconnect()
            .await
            .expect("disconnect failed");

        let operations = payloads
            .iter()
            .map(|payload| payload["operation"].as_str())
            .collect::<Vec<_>>();

        let expected_operations = if quotes_settled {
            vec![None, Some("unsubscribe"), Some("subscribe")]
        } else {
            vec![None]
        };

        assert_eq!(operations, expected_operations);
        assert!(
            payloads
                .iter()
                .all(|payload| payload["assets_ids"] == serde_json::json!([TEST_TOKEN_ID_YES]))
        );
    }

    #[rstest]
    #[tokio::test]
    async fn terminal_closure_cannot_race_delta_subscription_into_recreating_order_book() {
        let addr = start_mock_server(TestServerState::default()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.compute_effective_deltas = true;

        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        let instrument_id = instrument.id();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );
        client
            .subscriptions
            .ws_open_tokens
            .insert(Ustr::from(TEST_TOKEN_ID_YES));

        let subscriptions = client.subscriptions.clone();
        let closed_condition_ids_observer = subscriptions.closed_condition_ids.clone();
        let active_delta_subs_observer = subscriptions.active_delta_subs.clone();

        // Start with delta intent present, then race a second intent insertion after terminal
        // registration. Closure must remove the first and reject the second without recreating
        // its effective-delta book.
        client.subscriptions.active_delta_subs.insert(instrument_id);

        let closure_thread = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("closure test runtime")
                .block_on(subscriptions.retire_condition(TEST_CONDITION_ID, [instrument_id], None));
        });

        let deadline = std::time::Instant::now() + StdDuration::from_secs(3);

        while active_delta_subs_observer.contains(&instrument_id)
            || !closed_condition_ids_observer
                .lock()
                .contains(TEST_CONDITION_ID)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "closure did not retire delta intent before timeout"
            );
            std::thread::yield_now();
        }

        assert!(
            !client.subscriptions.add_delta_subscription_intent(
                instrument_id,
                client.config.compute_effective_deltas
            )
        );
        let recreated_order_book = client
            .subscriptions
            .order_books
            .contains_key(&instrument_id);
        closure_thread.join().expect("closure thread");

        assert!(!recreated_order_book);
        assert!(
            !client
                .subscriptions
                .active_delta_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .subscriptions
                .order_books
                .contains_key(&instrument_id)
        );
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(
            !client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TEST_TOKEN_ID_YES))
        );
    }

    #[rstest]
    #[tokio::test]
    async fn cancellation_drops_delayed_closure_refresh_before_mutation() {
        let reply_release = Arc::new(tokio::sync::Semaphore::new(0));
        let mut closed_market = gamma_market_expired_fixture_value();
        closed_market["closed"] = Value::Bool(true);

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([closed_market]),
                reply_release.clone(),
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.resolve_poll_interval_secs = 1;

        let mut instrument = instrument_from_gamma_fixture(gamma_market_expired_fixture_value());
        if let InstrumentAny::BinaryOption(binary) = &mut instrument {
            binary.expiration_ns = UnixNanos::from(1);
            crate::filters::set_market_closed(binary, false);
        }

        let instrument_id = instrument.id();
        client.instruments.insert(instrument_id, instrument);
        client.register_resolve_poll_task().unwrap();
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() == 1 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let closed_condition_ids = client.subscriptions.closed_condition_ids.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);

        let lock_thread = std::thread::spawn(move || {
            let _guard = closed_condition_ids.lock();
            locked_tx.send(()).expect("signal closure application gate");
            release_rx.recv().expect("release closure application gate");
        });

        locked_rx
            .recv_timeout(StdDuration::from_secs(3))
            .expect("closure application gate");

        reply_release.add_permits(1);
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.completed_replies.load(Ordering::SeqCst) == 1 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.stop_client();
        release_tx
            .send(())
            .expect("release closure application gate");
        lock_thread.join().expect("closure application gate thread");
        // Quiet period: cancellation after HTTP completion must still prevent positive closure
        // evidence or publication from crossing the application boundary.
        tokio::time::sleep(Duration::from_millis(100)).await;

        let cached = client
            .instruments
            .get_cloned(&instrument_id)
            .expect("cached instrument");
        assert_eq!(crate::filters::market_closed(&cached), Some(false));
        assert!(
            !client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(data_rx.try_recv().is_err());
        client.reset_client();
    }

    #[rstest]
    #[case("v1", true, "active", true)]
    #[case("v2", true, "active", true)]
    #[case("v2", false, "active", false)]
    #[case("v2", false, "resolved", true)]
    #[case("v1", false, "resolved", false)]
    #[tokio::test]
    async fn closure_refresh_registers_shared_terminal_condition(
        #[case] version: &str,
        #[case] closed: bool,
        #[case] status: &str,
        #[case] expected: bool,
    ) {
        let mut closed_market = gamma_market_expired_fixture_value();
        closed_market["closed"] = serde_json::json!(closed);
        closed_market["version"] = serde_json::json!(version);
        closed_market["positionIds"] =
            from_str(closed_market["clobTokenIds"].as_str().unwrap()).unwrap();
        closed_market["resolutionStatus"] = serde_json::json!(status);
        let mut cached = closed_market.clone();
        cached["resolutionStatus"] = serde_json::json!("active");
        cached["closed"] = serde_json::json!(false);

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                closed_market
            ]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (client, _data_rx) = create_test_client(addr);
        let mut instrument = instrument_from_gamma_fixture(cached);
        if let InstrumentAny::BinaryOption(binary) = &mut instrument {
            binary.expiration_ns = UnixNanos::from(1);
            crate::filters::set_market_closed(binary, false);
        }

        let instrument_id = instrument.id();
        client.subscriptions.active_quote_subs.insert(instrument_id);
        client.instruments.insert(instrument_id, instrument);

        let updated = crate::data::instruments::refresh_expired_market_closure(
            client.provider.http_client(),
            &client.instruments,
            &client.data_sender,
            UnixNanos::from(u64::MAX),
            &client.subscriptions,
            None,
            client.clock,
        )
        .await
        .expect("closure refresh");
        assert_eq!(updated, usize::from(expected));
        assert_eq!(
            market_closed(&client.instruments.get_cloned(&instrument_id).unwrap()),
            Some(expected)
        );

        assert_eq!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID),
            expected
        );
    }

    #[rstest]
    #[tokio::test]
    async fn cached_invalid_protocol_refuses_data_operations(
        #[values(None, Some("v3"))] version: Option<&str>,
        #[values("quotes", "status", "book", "trades", "token_route")] operation: &str,
    ) {
        let mut client = make_local_test_client();

        let InstrumentAny::BinaryOption(mut binary) =
            instrument_from_gamma_fixture(gamma_market_recheck_fixture_value())
        else {
            panic!("expected binary option")
        };

        let mut info = IndexMap::clone(binary.info.as_ref().unwrap());
        info.insert("market_version".into(), serde_json::json!(version));
        binary.info = Some(Params::new(info));
        let instrument = InstrumentAny::BinaryOption(binary);
        let instrument_id = instrument.id();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );

        let result = match operation {
            "quotes" => client.subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            )),
            "status" => client.subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            )),
            "book" => client.request_book_snapshot(RequestBookSnapshot::new(
                instrument_id,
                None,
                Some(client.client_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
            )),
            "trades" => client.request_trades(RequestTrades::new(
                instrument_id,
                None,
                None,
                None,
                Some(client.client_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
            )),
            "token_route" => client.resolve_token_id(instrument_id).map(|_| ()),
            _ => unreachable!(),
        };

        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "Unsupported Polymarket data protocol {}; expected v1 or v2",
                version.unwrap_or("missing"),
            )
        );
        assert!(!client.subscriptions.has_intent(instrument_id));
        assert!(client.subscriptions.pending_auto_loads.lock().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(client.tasks.all_finished());
    }

    #[rstest]
    #[case::quotes(ExpiredPath::Quotes, "0xTOKEN_EXPIRED")]
    #[case::book(ExpiredPath::BookSnapshot, "0xTOKEN_EXPIRED_BOOK")]
    #[case::trades(ExpiredPath::Trades, "0xCOND-EXPIRED-TRADES")]
    fn cached_expired_instrument_live_paths_honor_market_closure(
        #[case] path: ExpiredPath,
        #[case] raw_symbol: &str,
        #[values(None, Some(true), Some(false))] market_closed: Option<bool>,
    ) {
        let mut client = make_local_test_client();

        let expired = seed_instrument_with_context(
            &make_client_ws_ctx(&client),
            raw_symbol,
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-EXPIRED"),
                expiration_ns: Some(UnixNanos::from(1)),
                market_closed,
                ..SeedInstrumentContext::default()
            },
        );

        let result = match path {
            ExpiredPath::Quotes => client.subscribe_quotes(SubscribeQuotes::new(
                expired.id(),
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            )),
            ExpiredPath::BookSnapshot => client.request_book_snapshot(RequestBookSnapshot::new(
                expired.id(),
                Some(NonZeroUsize::new(10).expect("nonzero depth")),
                Some(client.client_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
            )),
            ExpiredPath::Trades => client.request_trades(RequestTrades::new(
                expired.id(),
                None,
                None,
                Some(NonZeroUsize::new(10).expect("nonzero limit")),
                Some(client.client_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
            )),
        };

        // Only a positive `closed=false` retains an expired market; unknown state retires it.
        let retained = market_closed == Some(false);

        assert_eq!(result.is_ok(), retained);

        if matches!(path, ExpiredPath::Quotes) {
            assert_eq!(
                client
                    .subscriptions
                    .active_quote_subs
                    .contains(&expired.id()),
                retained
            );
        }
    }

    #[rstest]
    fn snapshot_corrects_stale_tick(#[values(false, true)] effective: bool) {
        let (mut ctx, mut rx, id, mut snapshot) = integrity_context(effective);
        ctx.subscriptions.active_quote_subs.insert(id);
        ctx.book_snapshot_timeout = Duration::ZERO;
        let tick_of = || ctx.instruments.load()[&id].price_increment();
        let send_book = |snap| handle_market_message(MarketWsMessage::Book(snap), &ctx);

        let MarketWsMessage::PriceChange(mut delayed) =
            integrity_change(&snapshot, "0.505", "20", "")
        else {
            unreachable!()
        };

        delayed.price_changes[0].best_bid = Some("0.505".to_string());
        delayed.price_changes[0].best_ask = Some("0.7".to_string());
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);

        for timestamp in ["1699999999999", "1700000000000"] {
            delayed.timestamp = timestamp.to_string();
            handle_market_message(MarketWsMessage::PriceChange(delayed.clone()), &ctx);
        }

        assert!(rx.try_recv().is_err());

        // Gamma is late, then early
        for (tick, bid, price, millis, delayed_events) in [
            ("0.001", "0.505", "0.504", 10, 2),
            ("0.01", "0.5", "0.51", 20, 0),
        ] {
            snapshot.tick_size = Some(tick.to_string());
            snapshot.bids[1].price = bid.to_string();
            snapshot.timestamp = format!("17000000000{millis}");
            hash_snapshot(&mut snapshot);
            send_book(snapshot.clone());

            let DataEvent::Data(NautilusData::Instrument(corrected)) = rx.try_recv().unwrap()
            else {
                panic!("expected instrument before book");
            };

            assert_eq!(corrected.price_increment(), Price::from(tick));
            assert_eq!(
                corrected.ts_event(),
                parse_timestamp_ms(&snapshot.timestamp).unwrap()
            );
            assert!(ctx.instruments.load()[&id].same_definition(&corrected));

            let batches = collect_delta_batches(&mut rx);
            assert_eq!((batches.len(), batches[0].deltas.len()), (1, 5));
            let top = ctx
                .subscriptions
                .order_books
                .get(&id)
                .unwrap()
                .best_bid_price()
                .unwrap();
            let quote = ctx.subscriptions.last_quotes.get(&id).unwrap().bid_price;
            assert_eq!((top, top.precision), (Price::from(bid), 4));
            assert_eq!((quote, quote.precision), (Price::from(bid), 4));

            delayed.timestamp.clone_from(&snapshot.timestamp);
            handle_market_message(MarketWsMessage::PriceChange(delayed.clone()), &ctx);
            assert_eq!(
                std::iter::from_fn(|| rx.try_recv().ok()).count(),
                delayed_events
            );

            if tick == "0.01" {
                // Same-timestamp off-grid or conflicting snapshots must not publish
                let mut off_grid = snapshot.clone();
                off_grid.hash = None;
                off_grid.bids[1].price = "0.505".to_string();

                for reported in [None, Some("0.01"), Some("0.001")] {
                    off_grid.tick_size = reported.map(str::to_string);
                    send_book(off_grid.clone());
                    assert!(rx.try_recv().is_err());
                    assert!(!ctx.subscriptions.book_sync.book_gated(id));
                }
            }

            let change = serde_json::json!({
                "event_type": "price_change",
                "market": snapshot.market,
                "timestamp": format!("17000000000{}", millis + 1),
                "price_changes": [nex_change(&snapshot.asset_id, price, "20", "BUY", millis)],
            });
            dispatch_nex(&ctx, &change);
            assert_eq!(collect_delta_batches(&mut rx).len(), 1);
            assert!(!ctx.subscriptions.book_sync.book_gated(id));
        }

        // After reconnect clears book_integrity, last_snapshot_ticks still blocks stale snapshots and frames
        snapshot.timestamp = "1700000000021".to_string();
        snapshot.epoch = NEX_EPOCH.parse().ok();
        snapshot.seq = Some(21);
        snapshot.hash = None;
        send_book(snapshot.clone());

        while rx.try_recv().is_ok() {}

        handle_book_reconnect(&ctx, None);
        assert!(ctx.subscriptions.book_integrity.lock().is_empty());
        let _recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, id)
            .expect("pre-claim recovery");

        let ts = parse_timestamp_ms(&snapshot.timestamp).unwrap().as_u64();
        {
            let last = ctx.subscriptions.last_snapshot_ticks.get(&id).unwrap();

            for (offset, want) in [(-1_i64, true), (0, true), (1, false)] {
                let target = UnixNanos::from(ts.strict_add_signed(offset));
                assert_eq!(last.reseed_tick(target).is_some(), want);
            }
        }

        let mut stale = snapshot.clone();
        stale.tick_size = Some("0.001".to_string());
        stale.bids[1].price = "0.505".to_string();

        for (timestamp, seq) in [
            ("1700000000021", Some(20)),
            ("1700000000021", Some(21)),
            ("1700000000021", None),
            ("1700000000020", None),
        ] {
            stale.timestamp = timestamp.to_string();
            stale.epoch = seq.and(NEX_EPOCH.parse().ok());
            stale.seq = seq;
            send_book(stale.clone());
            assert!(rx.try_recv().is_err());
            assert!(!ctx.subscriptions.order_books.contains_key(&id));
            assert!(ctx.subscriptions.book_sync.book_gated(id));
        }

        ctx.subscriptions.last_quotes.remove(&id);

        for timestamp in ["1700000000020", "1700000000021"] {
            delayed.timestamp = timestamp.to_string();
            handle_market_message(MarketWsMessage::PriceChange(delayed.clone()), &ctx);
            assert!(rx.try_recv().is_err());
        }

        // An unsequenced reseed leaves book_integrity unsequenced, while last_snapshot_ticks keeps its floor
        snapshot.epoch = None;
        snapshot.seq = None;
        send_book(snapshot.clone());
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
        stale.timestamp = snapshot.timestamp.clone();

        for seq in [Some(20), Some(21), None] {
            stale.epoch = seq.and(NEX_EPOCH.parse().ok());
            stale.seq = seq;
            send_book(stale.clone());
            assert!(rx.try_recv().is_err());
            assert_eq!(tick_of(), Price::from("0.01"));
        }

        // An older tick change is ignored; a newer one overrides the snapshot's grid
        handle_market_message(
            make_tick_change_at(
                &snapshot.market,
                &snapshot.asset_id,
                "0.01",
                "0.001",
                "1700000000020",
            ),
            &ctx,
        );
        assert_eq!(tick_of(), Price::from("0.01"));
        assert!(ctx.subscriptions.last_snapshot_ticks.contains_key(&id));
        handle_market_message(
            make_tick_change(&snapshot.market, &snapshot.asset_id, "0.01", "0.001"),
            &ctx,
        );
        handle_market_message(MarketWsMessage::PriceChange(delayed), &ctx);
        assert_eq!(emitted_quotes(&mut rx).len(), 1);
    }

    #[rstest]
    #[case::tick(Some("0.001"), false)]
    #[case::tickless(None, false)]
    #[case::unsequenced_recovery(Some("0.001"), true)]
    fn snapshot_rejects_retired_price_change_epoch_after_reconnect(
        #[case] tick: Option<&str>,
        #[case] recover_first: bool,
    ) {
        let (mut ctx, mut rx, id, mut snapshot) = integrity_context(false);
        ctx.book_snapshot_timeout = Duration::ZERO;
        let change = serde_json::json!({
            "event_type": "price_change",
            "market": snapshot.market,
            "timestamp": "1700000000001",
            "price_changes": [nex_change(&snapshot.asset_id, "0.50", "20", "BUY", 7)],
        });
        dispatch_nex(&ctx, &change);
        assert_eq!(collect_delta_batches(&mut rx).len(), 2);

        if recover_first {
            snapshot.timestamp = "1700000000002".to_string();
            hash_snapshot(&mut snapshot);
            handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
            assert_eq!(collect_delta_batches(&mut rx).len(), 1);
            handle_book_reconnect(&ctx, None);
        }

        snapshot.timestamp = "1700000000003".to_string();
        snapshot.epoch = Some(NEX_NEXT_EPOCH.parse().unwrap());
        snapshot.seq = Some(1);
        snapshot.tick_size = tick.map(str::to_string);
        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
        let expected = Price::from(tick.unwrap_or("0.01"));
        assert_eq!(ctx.instruments.load()[&id].price_increment(), expected);

        handle_book_reconnect(&ctx, None);
        snapshot.epoch = Some(NEX_EPOCH.parse().unwrap());
        snapshot.seq = Some(8);

        let stale = if tick.is_some() { "0.01" } else { "0.001" };
        snapshot.tick_size = Some(stale.to_string());
        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);

        assert_eq!(ctx.instruments.load()[&id].price_increment(), expected);
        assert!(ctx.subscriptions.book_sync.book_gated(id));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn snapshot_after_last_unsubscribe_preserves_tick() {
        let (ctx, mut rx, id, mut snapshot) = integrity_context(false);
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
        ctx.subscriptions.unsubscribe(id, SubscriptionKind::Deltas);
        snapshot.timestamp = "1700000000010".to_string();
        snapshot.tick_size = Some("0.001".to_string());
        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        assert_eq!(
            ctx.instruments.load()[&id].price_increment(),
            Price::from("0.01")
        );
        assert!(rx.try_recv().is_err());

        ctx.subscriptions.active_trade_subs.insert(id);
        snapshot.timestamp = "1700000000005".to_string();
        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        assert_eq!(
            ctx.instruments.load()[&id].price_increment(),
            Price::from("0.001")
        );
    }

    #[rstest]
    #[case::below_min("0", "0.8", false)]
    #[case::above_max("0.4", "1.01", false)]
    #[case::at_bounds("0.001", "0.999", true)]
    #[case::crossed("0.75", "0.8", false)]
    #[case::locked("0.7", "0.8", true)]
    fn snapshot_tick_requires_prices_within_bounds(
        #[case] bid: &str,
        #[case] ask: &str,
        #[case] accepted: bool,
        #[values(false, true)] book: bool,
    ) {
        let (ctx, mut rx, id, mut snapshot) = integrity_context(false);
        if !book {
            ctx.subscriptions.unsubscribe(id, SubscriptionKind::Deltas);
        }

        ctx.subscriptions.active_quote_subs.insert(id);
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
        let previous = parse_timestamp_ms(&snapshot.timestamp).unwrap();
        snapshot.timestamp = "1700000000010".to_string();
        snapshot.tick_size = Some("0.001".to_string());

        snapshot.bids[0].price = bid.to_string();
        snapshot.asks[0].price = ask.to_string();
        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);

        let expected = if accepted { "0.001" } else { "0.01" };
        let retained = ctx.subscriptions.last_snapshot_ticks.get(&id).unwrap();
        let updates = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|event| matches!(event, DataEvent::Data(NautilusData::Instrument(_))))
            .count();

        assert_eq!(
            ctx.instruments.load()[&id].price_increment(),
            Price::from(expected)
        );
        assert_eq!(retained.is_stale(previous), accepted);
        assert_eq!(updates, usize::from(accepted));
    }

    #[rstest]
    #[case::tickless(true, "0.01")]
    #[case::unsequenced(false, "0.001")]
    fn snapshot_tick_tracks_publisher_without_deltas(
        #[case] tickless: bool,
        #[case] expected: &str,
        #[values(false, true)] quotes: bool,
    ) {
        let (ctx, mut rx, id, mut snapshot) = integrity_context(false);
        ctx.subscriptions.unsubscribe(id, SubscriptionKind::Deltas);

        if quotes {
            ctx.subscriptions.active_quote_subs.insert(id);
        } else {
            ctx.subscriptions.active_trade_subs.insert(id);
        }

        let a = Some(NEX_EPOCH.parse().unwrap());
        let b = Some(NEX_NEXT_EPOCH.parse().unwrap());
        snapshot.timestamp = "1700000000001".to_string();
        snapshot.epoch = a;
        snapshot.seq = Some(7);
        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);

        snapshot.timestamp = "1700000000002".to_string();

        if tickless {
            snapshot.epoch = b;
            snapshot.seq = Some(1);
            snapshot.tick_size = None;
        } else {
            snapshot.epoch = None;
            snapshot.seq = None;
        }

        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);

        while rx.try_recv().is_ok() {}

        snapshot.epoch = if tickless { a } else { b };
        snapshot.seq = Some(8);
        snapshot.tick_size = Some("0.001".to_string());
        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);

        assert_eq!(
            ctx.instruments.load()[&id].price_increment(),
            Price::from(expected)
        );
        assert_eq!(
            matches!(
                rx.try_recv(),
                Ok(DataEvent::Data(NautilusData::Instrument(_)))
            ),
            !tickless
        );
    }

    #[rstest]
    #[case::retired(None, NEX_EPOCH, 11, "0.7", "0.01")]
    #[case::lower(Some("0.01"), NEX_NEXT_EPOCH, 9, "0.7", "0.01")]
    #[case::equal(Some("0.01"), NEX_NEXT_EPOCH, 10, "0.7", "0.01")]
    #[case::invalid_ask(None, NEX_EPOCH, 11, "1.01", "0.001")]
    fn tickless_snapshot_preserves_publisher_order(
        #[case] initial: Option<&str>,
        #[case] replay: &str,
        #[case] seq: u64,
        #[case] ask: &str,
        #[case] expected: &str,
        #[values(false, true)] quotes: bool,
    ) {
        let (ctx, mut rx) = make_ws_ctx();
        let asset = "0xINTEGRITY";
        let id = seed_instrument(&ctx, asset, Price::from("0.01"), Quantity::from("0.01")).id();
        if quotes {
            ctx.subscriptions.active_quote_subs.insert(id);
        } else {
            ctx.subscriptions.active_trade_subs.insert(id);
        }

        for (epoch, seq, tick, ask) in [
            (NEX_EPOCH, 7, initial, "0.7"),
            (NEX_NEXT_EPOCH, 10, None, ask),
            (replay, seq, Some("0.001"), "0.7"),
        ] {
            let MarketWsMessage::Book(mut snap) =
                make_snapshot("0xMARKET", asset, &[("0.4", "1"), (ask, "2")])
            else {
                unreachable!()
            };

            snap.epoch = Some(epoch.parse().unwrap());
            snap.seq = Some(seq);
            snap.tick_size = tick.map(str::to_string);
            handle_market_message(MarketWsMessage::Book(snap), &ctx);
        }

        assert_eq!(
            ctx.instruments.load()[&id].price_increment(),
            Price::from(expected)
        );
        assert_eq!(emitted_quotes(&mut rx).len(), usize::from(quotes));
    }

    #[rstest]
    #[case::crossed("0.75", "0.8", None)]
    #[case::rounded_cross("0.70004", "0.70001", None)]
    #[case::invalid_ask("0.5", "1.01", None)]
    #[case::ticked_crossed("0.75", "0.8", Some("0.01"))]
    #[case::ticked_invalid_ask("0.5", "1.01", Some("0.01"))]
    #[case::corrected_crossed("0.75", "0.8", Some("0.001"))]
    #[case::corrected_invalid_ask("0.5", "1.01", Some("0.001"))]
    #[case::empty("", "", Some("0.6"))]
    fn invalid_snapshot_cannot_retire_publisher(
        #[case] bid: &str,
        #[case] ask: &str,
        #[case] tick: Option<&str>,
    ) {
        let (mut ctx, mut rx, id, mut snap) = integrity_context(false);
        ctx.book_snapshot_timeout = Duration::ZERO;
        snap.epoch = Some(NEX_EPOCH.parse().unwrap());
        snap.seq = Some(7);
        handle_market_message(MarketWsMessage::Book(snap.clone()), &ctx);
        assert_eq!(collect_delta_batches(&mut rx).len(), 2);

        snap.timestamp = "1700000000001".to_string();
        let _recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, id)
            .unwrap();
        let mut invalid = snap.clone();
        invalid.epoch = Some(NEX_NEXT_EPOCH.parse().unwrap());
        invalid.seq = Some(1);
        invalid.tick_size = tick.map(str::to_string);
        invalid.hash = None;

        if bid.is_empty() {
            invalid.bids.clear();
            invalid.asks.clear();
        } else {
            invalid.bids[1].price = bid.to_string();
            invalid.asks[0].price = ask.to_string();
        }

        handle_market_message(MarketWsMessage::Book(invalid), &ctx);
        assert!(ctx.subscriptions.book_sync.book_gated(id));
        assert!(rx.try_recv().is_err());
        handle_book_reconnect(&ctx, None);

        snap.seq = Some(8);
        snap.tick_size = Some("0.001".to_string());
        hash_snapshot(&mut snap);
        handle_market_message(MarketWsMessage::Book(snap), &ctx);
        assert_eq!(
            ctx.instruments.load()[&id].price_increment(),
            Price::from("0.001")
        );
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
    }

    #[rstest]
    fn quote_only_snapshot_corrects_stale_tick() {
        let (ctx, mut rx, id, mut snapshot) = integrity_context(true);
        ctx.subscriptions.unsubscribe(id, SubscriptionKind::Deltas);
        ctx.subscriptions.active_quote_subs.insert(id);
        snapshot.hash = None;

        let e1 = NEX_EPOCH.parse().ok();
        let e2 = NEX_NEXT_EPOCH.parse().ok();
        let e3 = Some(uuid::Uuid::nil());

        for (millis, epoch, seq, tick, bid, expected) in [
            (-1, None, None, Some("0.001"), "0.51", "0.01"),
            // Newer snapshots without a usable tick don't block an older one
            (20, None, None, None, "0.5", "0.01"),
            (20, None, None, Some("0"), "0.5", "0.01"),
            (20, None, None, Some("0.00001"), "0.5", "0.01"),
            (20, None, None, Some("0.03"), "0.5", "0.01"),
            (10, None, None, Some("0.001"), "0.505", "0.001"),
            (10, None, None, Some("0.01"), "0.5", "0.001"),
            (10, e1, Some(1), Some("0.01"), "0.5", "0.001"),
            (30, e1, Some(7), Some("0.01"), "0.5", "0.01"),
            (30, None, None, None, "0.502", "0.01"),
            (30, None, None, Some("0.01"), "0.503", "0.01"),
            (30, None, None, Some("0.01"), "0.5", "0.01"),
            (30, None, None, Some("0.001"), "0.505", "0.01"),
            (30, e1, Some(6), Some("0.001"), "0.506", "0.01"),
            (30, e1, Some(7), Some("0.001"), "0.506", "0.01"),
            (30, e1, Some(8), Some("0.001"), "0.505", "0.001"),
            (30, e2, Some(2), Some("0.01"), "0.5", "0.01"),
            (30, None, None, Some("0.01"), "0.5", "0.01"),
            (30, e2, Some(1), Some("0.001"), "0.505", "0.01"),
            (30, e1, Some(9), Some("0.001"), "0.505", "0.01"),
            (30, e2, Some(3), Some("0.001"), "0.505", "0.001"),
            (30, e1, None, None, "0.506", "0.001"),
            (30, e1, None, Some("0.001"), "0.506", "0.001"),
            // Snapshots on the current tick count too, and keep superseded epochs retired
            (40, None, None, Some("0.001"), "0.505", "0.001"),
            (40, e1, Some(10), Some("0.01"), "0.5", "0.001"),
            (41, e1, Some(11), Some("0.01"), "0.5", "0.001"),
            (40, e3, Some(1), Some("0.001"), "0.505", "0.001"),
            (40, e2, Some(4), Some("0.01"), "0.5", "0.001"),
            (41, e2, Some(5), Some("0.01"), "0.5", "0.001"),
            (35, None, None, Some("0.01"), "0.5", "0.001"),
        ] {
            snapshot.timestamp = (1_700_000_000_000_i64 + millis).to_string();
            snapshot.epoch = epoch;
            snapshot.seq = seq;
            snapshot.tick_size = tick.map(str::to_string);
            snapshot.bids[1].price = bid.to_string();
            handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
            assert_eq!(
                ctx.instruments.load()[&id].price_increment(),
                Price::from(expected)
            );
        }

        let bids: Vec<_> = emitted_quotes(&mut rx)
            .into_iter()
            .map(|quote| quote.bid_price)
            .collect();
        assert_eq!(bids, ["0.5", "0.505", "0.5", "0.505"].map(Price::from));

        // A current-tick snapshot seeds once without reseeding on repeat; a stale one cannot seed
        ctx.subscriptions.add_delta_subscription_intent(id, true);
        let stale = snapshot.clone();
        snapshot.timestamp = "1700000000040".to_string();
        snapshot.tick_size = Some("0.001".to_string());
        snapshot.bids[1].price = "0.505".to_string();

        for batches in [1, 0] {
            handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
            assert_eq!(collect_delta_batches(&mut rx).len(), batches);
        }

        ctx.subscriptions.unsubscribe(id, SubscriptionKind::Deltas);
        ctx.subscriptions.add_delta_subscription_intent(id, true);
        handle_market_message(MarketWsMessage::Book(stale), &ctx);
        assert!(collect_delta_batches(&mut rx).is_empty());
        assert_eq!(
            ctx.subscriptions.order_books.get(&id).unwrap().update_count,
            0
        );
        assert!(ctx.subscriptions.book_sync.book_gated(id));
    }

    #[rstest]
    fn snapshot_preserves_tick(
        #[values(false, true)] book: bool,
        #[values(
            "tick", "clob", "reset", "stale", "hash", "price", "size", "epoch", "bounds"
        )]
        reason: &str,
    ) {
        let (ctx, mut rx, id, mut snapshot) = integrity_context(false);
        if !book {
            ctx.subscriptions.unsubscribe(id, SubscriptionKind::Deltas);
        }

        ctx.subscriptions.active_quote_subs.insert(id);

        while rx.try_recv().is_ok() {}

        snapshot.tick_size = Some("0.001".to_string());
        snapshot.timestamp = "1700000000010".to_string();
        snapshot.hash = None;

        match reason {
            "tick" => handle_market_message(
                make_tick_change(&snapshot.market, &snapshot.asset_id, "0.01", "0.01"),
                &ctx,
            ),
            "clob" => ctx
                .instrument_update_state
                .lock()
                .record_recovered_tick(snapshot.asset_id, UnixNanos::from(1)),
            "reset" => ctx.instrument_update_state.lock().retire_generation(),
            "stale" => snapshot.timestamp = "1699999999999".to_string(),
            "hash" => snapshot.hash = Some("0xBAD".to_string()),
            "price" => snapshot.bids[0].price = "0.4005".to_string(),
            "size" => {
                snapshot.bids[0].size = "0".to_string();
                snapshot.bids[1].price = "0.505".to_string();
            }
            "epoch" => snapshot.epoch = NEX_EPOCH.parse().ok(),
            "bounds" => {
                snapshot.bids.clear();
                snapshot.asks.clear();
                snapshot.tick_size = Some("0.6".to_string());
            }
            _ => unreachable!(),
        }

        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);

        assert_eq!(
            ctx.instruments.load()[&id].price_increment(),
            Price::from("0.01")
        );
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, DataEvent::Data(NautilusData::Instrument(_))))
        );

        if matches!(reason, "stale" | "hash" | "size" | "epoch") {
            assert!(events.is_empty());
        }
    }

    #[rstest]
    fn snapshot_preserves_tick_of_closed_market() {
        let (ctx, _rx, id) = resolution_context("0xTOKEN_CLOSED");
        let MarketWsMessage::Book(mut snapshot) =
            make_snapshot("0xCOND-BTC", "0xTOKEN_CLOSED", &[("0.5", "10")])
        else {
            unreachable!()
        };
        snapshot.tick_size = Some("0.001".to_string());

        assert!(SnapshotTick::prepare(&snapshot, &ctx, id).is_some());
        ctx.subscriptions
            .lock_closed_conditions()
            .insert("0xCOND-BTC".to_string());
        assert!(SnapshotTick::prepare(&snapshot, &ctx, id).is_none());
    }

    #[rstest]
    fn tick_size_change_clears_book_and_marks_pending() {
        let asset_id_str = "0xTOKEN";
        let token_ustr = Ustr::from(asset_id_str);
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.001"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        let prior_quote = QuoteTick::new(
            instrument_id,
            Price::from("0.504"),
            Price::from("0.506"),
            Quantity::from("5.00"),
            Quantity::from("8.00"),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        ctx.subscriptions
            .last_quotes
            .insert(instrument_id, prior_quote);

        let snap = make_snapshot(
            market,
            asset_id_str,
            &[
                ("0.501", "10"),
                ("0.504", "5"),
                ("0.506", "8"),
                ("0.509", "12"),
            ],
        );
        handle_market_message(snap, &ctx);
        assert!(ctx.subscriptions.order_books.contains_key(&instrument_id));

        while data_rx.try_recv().is_ok() {}

        let change = make_tick_change(market, asset_id_str, "0.001", "0.01");
        handle_market_message(change, &ctx);

        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));

        {
            let integrity = ctx.subscriptions.book_integrity.lock();
            let state = &integrity[&instrument_id];
            assert!(!state.is_stale_snapshot(UnixNanos::default(), None, || false));
            assert!(!state.snapshot_verified());
            let ts = UnixNanos::from(1_700_000_001_000_000_000);
            assert!(state.snapshot_tick_mismatch(Some("0.001"), ts, []));
            assert!(!state.snapshot_tick_mismatch(Some("0.01"), ts, []));
            assert!(state.snapshot_tick_mismatch(None, UnixNanos::from(ts.as_u64() - 1), []));
            assert!(!state.snapshot_tick_mismatch(None, ts, ["0.50"]));
            assert!(state.snapshot_tick_mismatch(None, ts, ["0.505"]));
            assert!(state.snapshot_tick_mismatch(Some("0.01"), ts, ["0.505"]));
        }

        assert!(ctx.subscriptions.last_quotes.contains_key(&instrument_id));
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));

        let meta = ctx
            .subscriptions
            .token_meta
            .get(&token_ustr)
            .expect("token_meta");
        assert_eq!(meta.price_precision, 4);

        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, DataEvent::Data(NautilusData::Instrument(_)))),
            "expected rebuilt instrument event, found: {events:?}",
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                DataEvent::Data(data) if !matches!(data, NautilusData::Instrument(_))
            )),
            "tick size change must not emit market data: {events:?}",
        );
    }

    #[rstest]
    fn matching_hash_recovers_lagging_snapshots(#[values(false, true)] effective: bool) {
        let (mut ctx, mut data_rx, instrument_id, mut snapshot) = integrity_context(effective);
        collect_delta_batches(&mut data_rx);
        ctx.book_snapshot_timeout = Duration::ZERO;
        handle_book_reconnect(&ctx, None);
        snapshot.timestamp = "1794388079083".to_string();
        snapshot.tick_size = Some("0.001".to_string());
        hash_snapshot(&mut snapshot);

        let MarketWsMessage::PriceChange(mut pc) =
            integrity_change(&snapshot, "0.5", "23", snapshot.hash.as_deref().unwrap())
        else {
            unreachable!()
        };

        pc.timestamp = "1794388079085".to_string();
        let mut rejected = snapshot.clone();
        rejected.timestamp = pc.timestamp.clone();

        for (before, message) in [
            ("0.01", MarketWsMessage::PriceChange(pc.clone())),
            ("0.001", MarketWsMessage::Book(rejected)),
        ] {
            let recovery = ctx
                .subscriptions
                .book_sync
                .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
                .unwrap();
            handle_market_message(message, &ctx);
            assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));
            assert!(data_rx.try_recv().is_err());
            assert!(recovery.begin_replacement());
            handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
            assert!(!recovery.is_accepted());
            assert!(data_rx.try_recv().is_err());
            assert_eq!(
                ctx.instruments.load()[&instrument_id].price_increment(),
                Price::from(before)
            );
            recovery.gate.open();
            handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
            assert!(recovery.is_accepted());
            assert_eq!(
                ctx.instruments.load()[&instrument_id].price_increment(),
                Price::from("0.001")
            );
            assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
            let batches = collect_delta_batches(&mut data_rx);
            assert_eq!(batches.len(), 1);
            assert_eq!(batches[0].deltas.len(), 5);
            assert_eq!(batches[0].deltas[0].action, BookAction::Clear);
            assert_eq!(
                batches[0].ts_event,
                UnixNanos::from(1_794_388_079_083_000_000_u64)
            );
            assert!(
                batches[0]
                    .deltas
                    .iter()
                    .all(|delta| delta.flags & RecordFlag::F_SNAPSHOT as u8 != 0)
            );
        }

        pc.timestamp = "1794388079087".to_string();
        pc.price_changes[0].size = "24".to_string();
        handle_market_message(MarketWsMessage::PriceChange(pc), &ctx);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
    }

    #[rstest]
    fn tick_size_change_noop_preserves_book_and_quote() {
        let asset_id_str = "2021";
        let token_ustr = Ustr::from(asset_id_str);
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.0100"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        ctx.subscriptions.order_books.insert(
            instrument_id,
            OrderBook::new(instrument_id, BookType::L2_MBP),
        );

        let snap = make_snapshot(
            market,
            asset_id_str,
            &[("0.50", "10"), ("0.54", "5"), ("0.56", "8"), ("0.59", "12")],
        );
        handle_market_message(snap, &ctx);
        let book_ts_before = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("book entry")
            .ts_last;

        while data_rx.try_recv().is_ok() {}

        let change = make_tick_change(market, asset_id_str, "0.01", "0.01");
        handle_market_message(change, &ctx);

        let book_after = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("book entry");
        assert_eq!(book_after.ts_last, book_ts_before);
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        let meta = ctx
            .subscriptions
            .token_meta
            .get(&token_ustr)
            .expect("token_meta");
        assert_eq!(meta.price_precision, 4);
        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert!(
            events.is_empty(),
            "no-op tick change must not emit events: {events:?}",
        );
    }

    #[rstest]
    #[case::same_precision("0.005", "0.001", 3, "0.999")]
    #[case::between_non_power_ticks("0.005", "0.0025", 4, "0.9975")]
    fn tick_size_change_rebuilds_exact_increment(
        #[case] old_tick: &str,
        #[case] new_tick: &str,
        #[case] expected_tick_decimals: u8,
        #[case] expected_max: &str,
    ) {
        let asset_id_str = "0xTOKEN_VALUE";
        let token_ustr = Ustr::from(asset_id_str);
        let market = "0xMARKET";

        let (ctx, mut data_rx) = make_ws_ctx();
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from(old_tick),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        ctx.subscriptions.order_books.insert(
            instrument_id,
            OrderBook::new(instrument_id, BookType::L2_MBP),
        );

        let change = make_tick_change(market, asset_id_str, old_tick, new_tick);
        handle_market_message(change, &ctx);

        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        let meta = ctx
            .subscriptions
            .token_meta
            .get(&token_ustr)
            .expect("token_meta");
        assert_eq!(meta.price_precision, 4);

        let rebuilt = ctx
            .instruments
            .load()
            .get(&instrument_id)
            .cloned()
            .expect("rebuilt instrument");
        assert_eq!(rebuilt.price_increment(), Price::from(new_tick));
        assert_eq!(rebuilt.price_precision(), 4);
        assert_eq!(rebuilt.price_increment().precision, 4);
        assert_eq!(
            rebuilt.min_price_increment_precision(),
            expected_tick_decimals
        );
        assert_eq!(rebuilt.min_price(), Some(Price::from(new_tick)));
        assert_eq!(rebuilt.max_price(), Some(Price::from(expected_max)));

        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, DataEvent::Data(NautilusData::Instrument(_)))),
            "expected rebuilt instrument event, found: {events:?}",
        );
    }

    #[rstest]
    fn tick_size_change_rejects_older_timestamp() {
        let asset_id = "0xTOKEN_STALE_TICK";
        let market = "0xMARKET";
        let (ctx, mut data_rx) = make_ws_ctx();
        let instrument = seed_instrument(
            &ctx,
            asset_id,
            Price::from("0.0100"),
            Quantity::from("0.01"),
        );

        handle_market_message(
            make_tick_change_at(market, asset_id, "0.01", "0.005", "1700000002000"),
            &ctx,
        );
        handle_market_message(
            make_tick_change_at(market, asset_id, "0.005", "0.001", "1700000001000"),
            &ctx,
        );

        let effective = ctx
            .instruments
            .get_cloned(&instrument.id())
            .expect("effective instrument");
        let instrument_events = std::iter::from_fn(|| data_rx.try_recv().ok())
            .filter(|event| matches!(event, DataEvent::Data(NautilusData::Instrument(_))))
            .count();

        assert_eq!(effective.price_increment(), Price::from("0.005"));
        assert_eq!(effective.price_precision(), 4);
        assert_eq!(instrument_events, 1);
    }

    #[rstest]
    fn duplicate_tick_size_change_advances_timestamp_provenance() {
        let asset_id = "0xTOKEN_DUPLICATE_TICK";
        let market = "0xMARKET";
        let (ctx, mut data_rx) = make_ws_ctx();
        let instrument = seed_instrument(
            &ctx,
            asset_id,
            Price::from("0.0100"),
            Quantity::from("0.01"),
        );

        handle_market_message(
            make_tick_change_at(market, asset_id, "0.01", "0.01", "1700000002000"),
            &ctx,
        );
        handle_market_message(
            make_tick_change_at(market, asset_id, "0.01", "0.005", "1700000001000"),
            &ctx,
        );

        let effective = ctx
            .instruments
            .get_cloned(&instrument.id())
            .expect("effective instrument");
        let instrument_events = std::iter::from_fn(|| data_rx.try_recv().ok())
            .filter(|event| matches!(event, DataEvent::Data(NautilusData::Instrument(_))))
            .count();

        assert_eq!(effective.price_increment(), Price::from("0.01"));
        assert_eq!(effective.price_precision(), 4);
        assert_eq!(instrument_events, 0);
    }

    #[rstest]
    fn tick_size_change_before_instrument_load_overlays_gamma() {
        let asset_id = "0xTOKEN_EARLY_TICK";
        let market = "0xMARKET";
        let (ctx, mut data_rx) = make_ws_ctx();

        handle_market_message(make_tick_change(market, asset_id, "0.01", "0.005"), &ctx);

        let gamma_instrument =
            stub_instrument(asset_id, Price::from("0.01"), Quantity::from("0.01"));
        assert!(apply_live_instrument(
            &ctx.subscriptions.closed_condition_ids,
            &ctx.instrument_update_state.lock(),
            &ctx.instruments,
            &ctx.subscriptions.token_meta,
            true,
            &gamma_instrument,
            |instrument| {
                ctx.data_sender
                    .send(DataEvent::Data(instrument.unwrap().clone().into()))
                    .expect("data event receiver");
            },
        ));

        let effective = ctx
            .instruments
            .get_cloned(&gamma_instrument.id())
            .expect("effective instrument");

        let published = match data_rx.try_recv().expect("instrument event") {
            DataEvent::Data(NautilusData::Instrument(instrument)) => instrument,
            other => panic!("Expected instrument event, was {other:?}"),
        };

        for instrument in [&effective, &published] {
            assert_eq!(instrument.price_precision(), 4);
            assert_eq!(instrument.price_increment(), Price::from("0.005"));
        }
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn tick_size_change_preserves_market_closure_state(#[case] closed: bool) {
        let asset_id_str = "0xTOKEN_CLOSURE";
        let market = "0xMARKET";

        let (ctx, mut data_rx) = make_ws_ctx();

        let inst = seed_instrument_with_context(
            &ctx,
            asset_id_str,
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                market_closed: Some(closed),
                ..SeedInstrumentContext::default()
            },
        );

        let instrument_id = inst.id();

        handle_market_message(
            make_tick_change(market, asset_id_str, "0.001", "0.01"),
            &ctx,
        );

        let rebuilt = ctx
            .instruments
            .load()
            .get(&instrument_id)
            .cloned()
            .expect("rebuilt instrument");

        assert_eq!(rebuilt.price_increment(), Price::from("0.01"));
        assert_eq!(crate::filters::market_closed(&rebuilt), Some(closed));

        let event = data_rx.try_recv().expect("tick size instrument event");

        let DataEvent::Data(NautilusData::Instrument(published)) = event else {
            panic!("Expected instrument event, was {event:?}");
        };

        assert_eq!(published.id(), instrument_id);
        assert_eq!(published.price_increment(), Price::from("0.01"));
        assert_eq!(crate::filters::market_closed(&published), Some(closed));
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    fn tick_size_change_does_not_mark_pending_for_trade_only_sub() {
        let asset_id_str = "0xTOKEN6";
        let market = "0xMARKET";

        let (ctx, mut data_rx) = make_ws_ctx();
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.001"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_trade_subs.insert(instrument_id);

        let change = make_tick_change(market, asset_id_str, "0.001", "0.01");
        handle_market_message(change, &ctx);

        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, DataEvent::Data(NautilusData::Instrument(_)))),
            "instrument update must still be emitted: {events:?}",
        );
    }

    #[rstest]
    fn pending_persists_when_snapshot_has_corrupt_level() {
        let asset_id_str = "0xTOKEN7";

        let (ctx, _data_rx) = make_ws_ctx();
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        ctx.subscriptions.active_quote_subs.insert(instrument_id);
        ctx.subscriptions.book_sync.request_recovery_if_subscribed(
            &ctx.subscriptions.active_delta_subs,
            instrument_id,
            Instant::now(),
        );

        let snap = MarketWsMessage::Book(PolymarketBookSnapshot {
            market: Ustr::from("0xMARKET"),
            asset_id: Ustr::from(asset_id_str),
            bids: vec![level("not-a-number", "1"), level("0.49", "10")],
            asks: vec![level("0.51", "8"), level("0.55", "12")],
            timestamp: "1700000000000".to_string(),
            hash: None,
            epoch: None,
            seq: None,
            min_order_size: None,
            tick_size: None,
            neg_risk: None,
            last_trade_price: None,
            version: None,
        });

        handle_market_message(snap, &ctx);

        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));
    }

    #[rstest]
    #[case::initial_snapshot(false)]
    #[case::tick_change_recovery(true)]
    fn snapshot_hash_mismatch_gates_until_valid_snapshot(
        #[case] already_pending: bool,
        #[values(
            include_str!("../../test_data/ws_book_snapshot_captured.json"),
            include_str!("../../test_data/ws_book_snapshot_v2_captured.json")
        )]
        fixture: &str,
    ) {
        let valid: PolymarketBookSnapshot =
            serde_json::from_str(fixture).expect("captured snapshot should deserialize");
        let asset_id = valid.asset_id.as_str();
        let (mut ctx, mut data_rx) = make_ws_ctx();

        let inst = seed_instrument_with_context(
            &ctx,
            asset_id,
            Price::from("0.01"),
            Quantity::from("0.000001"),
            SeedInstrumentContext {
                min_order_size: Some("5"),
                neg_risk: Some(false),
                ..SeedInstrumentContext::default()
            },
        );

        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        ctx.subscriptions.active_quote_subs.insert(instrument_id);
        if already_pending {
            ctx.subscriptions.book_sync.request_recovery_if_subscribed(
                &ctx.subscriptions.active_delta_subs,
                instrument_id,
                Instant::now(),
            );
        }

        // The mismatch-triggered recovery resubscribes the token; keep it owned
        // so the replacement send succeeds like production instead of failing
        // the episode on the empty test handle.
        let (ws_tx, ws_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.subscriptions.ws_client =
            crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(
                ws_tx,
                &[asset_id],
            );
        ctx._ws_rx = Some(ws_rx);

        let mut divergent = valid.clone();
        divergent.bids[0].size = "3149725.71".to_string();
        handle_market_message(MarketWsMessage::Book(divergent), &ctx);

        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));
        assert!(!ctx.subscriptions.last_quotes.contains_key(&instrument_id));
        assert!(data_rx.try_recv().is_err());

        // The claimed recovery's replacement send races snapshot acceptance: a
        // snapshot arriving mid-send is dropped without side effects, so
        // re-feed until the replayed snapshot lands, yielding between feeds
        // so the in-flight send can complete.
        let mut events: Vec<DataEvent> = Vec::new();

        for _ in 0..50 {
            // Play the handler role: answer the cycle so the send can complete
            if let Some(ws_rx) = ctx._ws_rx.as_mut() {
                while let Ok(cmd) = ws_rx.try_recv() {
                    if let crate::websocket::handler::HandlerCommand::CycleMarketSubscription {
                        responder,
                        gate,
                        ..
                    } = cmd
                    {
                        // Mirror the handler: the gate opens on leg-2 success.
                        gate.open();
                        let _ = responder
                            .send(crate::websocket::handler::CycleMarketOutcome::Completed);
                    }
                }
            }

            handle_market_message(MarketWsMessage::Book(valid.clone()), &ctx);
            events.extend(std::iter::from_fn(|| data_rx.try_recv().ok()));

            if events.len() >= 2 {
                break;
            }

            std::thread::sleep(Duration::from_millis(1));
        }

        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .map(|book| (book.best_bid_price(), book.best_ask_price())),
            Some((
                valid
                    .bids
                    .last()
                    .map(|level| Price::from(level.price.as_str())),
                valid
                    .asks
                    .last()
                    .map(|level| Price::from(level.price.as_str())),
            ))
        );
        assert!(ctx.subscriptions.last_quotes.contains_key(&instrument_id));
        assert_eq!(events.len(), 2);
        // Order-insensitive by design: a pre-acceptance replay may emit the Quote,
        // since quotes also flow for gated snapshots.
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, DataEvent::Data(NautilusData::BookDeltas(_))))
                .count(),
            1,
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, DataEvent::Data(NautilusData::Quote(_))))
                .count(),
            1,
        );
    }

    #[rstest]
    fn integrity_shared_hash_frames_publish_each_normalized_batch(
        #[values(false, true)] effective: bool,
        #[values(0, 10)] timeout_secs: u64,
    ) {
        let (mut ctx, mut rx, instrument_id, snapshot) = integrity_context(effective);
        ctx.book_snapshot_timeout = Duration::from_secs(timeout_secs);
        let mut final_snapshot = snapshot.clone();
        final_snapshot.timestamp = "1700000002000".to_string();
        final_snapshot.bids = vec![level("0.4", "17"), level("0.5", "29")];
        hash_snapshot(&mut final_snapshot);
        let hash = final_snapshot.hash.as_deref().unwrap();
        let mut consumer = OrderBook::new(instrument_id, BookType::L2_MBP);
        consumer
            .apply_deltas(&collect_delta_batches(&mut rx)[0])
            .unwrap();
        handle_market_message(integrity_change(&snapshot, "0.4", "17", hash), &ctx);
        let first = collect_delta_batches(&mut rx);
        handle_market_message(integrity_change(&snapshot, "0.5", "29", hash), &ctx);
        let second = collect_delta_batches(&mut rx);

        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);

        for batch in first.iter().chain(&second) {
            assert_eq!(batch.deltas.len(), 1);
            assert_eq!(batch.deltas[0].flags, RecordFlag::F_LAST as u8);
            consumer.apply_deltas(batch).unwrap();
        }

        assert_eq!(
            consumer.bids_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![
                ("0.5".parse().unwrap(), "29".parse().unwrap()),
                ("0.4".parse().unwrap(), "17".parse().unwrap()),
            ]
        );
        let book = ctx.subscriptions.order_books.get(&instrument_id).unwrap();
        assert_eq!(consumer.bids_as_map(None), book.bids_as_map(None));
        assert_eq!(consumer.asks_as_map(None), book.asks_as_map(None));
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
    }

    #[rstest]
    fn integrity_unverifiable_changes_preserve_high_water_without_recovery(
        #[values(false, true)] effective: bool,
        #[values(false, true)] newer_timestamp: bool,
    ) {
        let (ctx, mut rx, instrument_id, snapshot) = integrity_context(effective);
        collect_delta_batches(&mut rx);
        handle_market_message(integrity_change(&snapshot, "0.4", "17", "unresolved"), &ctx);
        let mut next = integrity_change(&snapshot, "0.5", "29", "distinct-hash");
        if newer_timestamp {
            let MarketWsMessage::PriceChange(change) = &mut next else {
                unreachable!()
            };

            change.timestamp = "1700000003000".to_string();
        }

        handle_market_message(next, &ctx);
        let updates = collect_delta_batches(&mut rx);
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);

        assert_eq!(updates.len(), 2);
        assert!(collect_delta_batches(&mut rx).is_empty());
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .bids_as_map(None)
                .into_iter()
                .collect::<Vec<_>>(),
            vec![
                ("0.5".parse().unwrap(), "29".parse().unwrap()),
                ("0.4".parse().unwrap(), "17".parse().unwrap()),
            ]
        );
    }

    #[rstest]
    fn integrity_snapshot_compares_against_published_changes(
        #[values(false, true)] effective: bool,
    ) {
        let (ctx, mut rx, instrument_id, mut snapshot) = integrity_context(effective);
        collect_delta_batches(&mut rx);
        handle_market_message(integrity_change(&snapshot, "0.4", "17", "unresolved"), &ctx);
        let updates = collect_delta_batches(&mut rx);
        snapshot.timestamp = "1700000002000".to_string();
        snapshot.bids = vec![level("0.4", "17"), level("0.5", "29")];
        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        let batches = collect_delta_batches(&mut rx);

        assert_eq!(updates.len(), 1);
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0].deltas[0].action,
            if effective {
                BookAction::Update
            } else {
                BookAction::Clear
            }
        );
        assert_eq!(batches[0].deltas.len(), if effective { 1 } else { 5 });
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn integrity_unverifiable_changes_do_not_arm_deadlines(#[values(0, 20)] timeout_ms: u64) {
        let (mut ctx, mut rx, instrument_id, snapshot) = integrity_context(false);
        collect_delta_batches(&mut rx);
        ctx.book_snapshot_timeout = Duration::from_millis(timeout_ms);
        handle_market_message(integrity_change(&snapshot, "0.4", "17", "unresolved"), &ctx);
        tokio::time::advance(Duration::from_secs(30)).await;

        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(ctx.subscriptions.order_books.contains_key(&instrument_id));
        assert!(ctx.task_group.as_ref().unwrap().is_empty());
    }

    #[rstest]
    fn integrity_incomplete_snapshot_does_not_reuse_verified_context() {
        let (ctx, mut rx, instrument_id, mut snapshot) = integrity_context(false);
        collect_delta_batches(&mut rx);
        snapshot.timestamp = "1700000002000".to_string();
        hash_snapshot(&mut snapshot);
        snapshot.tick_size = None;
        snapshot.last_trade_price = None;
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);

        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
        assert!(!ctx.subscriptions.book_integrity.lock()[&instrument_id].snapshot_verified());
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
    }

    #[rstest]
    fn integrity_missing_mutable_inputs_do_not_interrupt_publication(
        #[values(false, true)] effective: bool,
        #[values(0, 10)] timeout_secs: u64,
        #[values("tick_size", "last_trade_price", "both")] missing: &str,
    ) {
        let (mut ctx, mut rx, instrument_id, mut snapshot) = integrity_context(effective);
        collect_delta_batches(&mut rx);
        ctx.book_snapshot_timeout = Duration::from_secs(timeout_secs);
        snapshot.timestamp = "1700000002000".to_string();
        snapshot.tick_size = Some("0.001".to_string());
        snapshot.last_trade_price = Some("0.090".to_string());
        snapshot.bids[0].size = "17".to_string();
        hash_snapshot(&mut snapshot);
        if missing != "last_trade_price" {
            snapshot.tick_size = None;
        }

        if missing != "tick_size" {
            snapshot.last_trade_price = None;
        }

        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        let snapshot_batches = collect_delta_batches(&mut rx);
        handle_market_message(integrity_change(&snapshot, "0.5", "29", "next-hash"), &ctx);
        let incremental_batches = collect_delta_batches(&mut rx);

        assert_eq!(snapshot_batches.len(), 1);
        assert_eq!(incremental_batches.len(), 1);
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        let book = ctx.subscriptions.order_books.get(&instrument_id).unwrap();
        assert_eq!(
            book.bids_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![
                ("0.5".parse().unwrap(), "29".parse().unwrap()),
                ("0.4".parse().unwrap(), "17".parse().unwrap())
            ]
        );
    }

    #[rstest]
    fn integrity_incrementals_without_mutable_inputs_publish_after_verified_snapshot(
        #[values(false, true)] effective: bool,
        #[values(0, 10)] timeout_secs: u64,
        #[values("", "unverifiable")] hash: &str,
    ) {
        let (mut ctx, mut rx, instrument_id, snapshot) = integrity_context(effective);
        collect_delta_batches(&mut rx);
        ctx.book_snapshot_timeout = Duration::from_secs(timeout_secs);
        handle_market_message(integrity_change(&snapshot, "0.4", "17", hash), &ctx);
        let batches = collect_delta_batches(&mut rx);

        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas.len(), 1);
        assert_eq!(batches[0].deltas[0].order.price, Price::from("0.40"));
        assert_eq!(batches[0].deltas[0].order.size, Quantity::from("17.00"));
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
    }

    #[rstest]
    #[tokio::test]
    async fn integrity_disconnect_retains_published_baseline(
        #[values(false, true)] effective: bool,
        #[values("1700000001000", "1700000002000")] timestamp: &str,
    ) {
        let (mut ctx, mut rx, instrument_id, snapshot) = integrity_context(effective);
        let mut consumer = OrderBook::new(instrument_id, BookType::L2_MBP);
        consumer
            .apply_deltas(&collect_delta_batches(&mut rx)[0])
            .unwrap();
        handle_market_message(integrity_change(&snapshot, "0.4", "17", "unresolved"), &ctx);
        consumer
            .apply_deltas(&collect_delta_batches(&mut rx)[0])
            .unwrap();
        let (mut client, _client_rx) = create_test_client("127.0.0.1:1".parse().unwrap());
        client.instruments = ctx.instruments.clone();
        client.subscriptions = ctx.subscriptions.clone();
        client.tasks = ctx.task_group.take().unwrap();
        client.cancellation_token = ctx.cancellation_token.clone();
        client
            .session_established
            .store(true, std::sync::atomic::Ordering::Release);
        client.disconnect().await.unwrap();
        assert!(ctx.subscriptions.book_integrity.lock().is_empty());
        assert!(
            ctx.subscriptions
                .book_sync
                .has_accepted_snapshot(instrument_id)
        );
        assert_eq!(
            consumer.bids_as_map(None),
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .bids_as_map(None)
        );
        client.tasks.start_generation().unwrap();
        client.cancellation_token = client.tasks.cancellation_token();
        ctx.tasks = client.tasks.spawner().unwrap();
        ctx.cancellation_token = client.cancellation_token.clone();
        let mut replacement = snapshot;
        replacement.timestamp = timestamp.to_string();
        replacement.bids[0].size = "19".to_string();
        hash_snapshot(&mut replacement);
        handle_market_message(MarketWsMessage::Book(replacement), &ctx);
        let batches = collect_delta_batches(&mut rx);

        if timestamp == "1700000001000" {
            assert!(batches.is_empty());
        } else {
            assert_eq!(batches.len(), 1);
            consumer.apply_deltas(&batches[0]).unwrap();
        }

        let book = ctx.subscriptions.order_books.get(&instrument_id).unwrap();
        assert_eq!(consumer.bids_as_map(None), book.bids_as_map(None));
        assert_eq!(consumer.asks_as_map(None), book.asks_as_map(None));
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        drop(book);

        client
            .subscriptions
            .unsubscribe(instrument_id, SubscriptionKind::Deltas);
        assert!(
            client
                .subscriptions
                .add_delta_subscription_intent(instrument_id, effective)
        );
        assert!(
            !ctx.subscriptions
                .book_sync
                .has_accepted_snapshot(instrument_id)
        );
    }

    #[rstest]
    fn integrity_invalid_snapshot_cannot_advance_accepted_timestamp() {
        let (ctx, mut rx, instrument_id, snapshot) = integrity_context(false);
        collect_delta_batches(&mut rx);
        ctx.subscriptions.book_sync.seed_pending_snapshots(
            &ctx.subscriptions.active_delta_subs,
            &[instrument_id],
            Duration::from_secs(60),
            Instant::now(),
        );
        let mut corrupt = snapshot.clone();
        corrupt.timestamp = "1800000000000".to_string();
        handle_market_message(MarketWsMessage::Book(corrupt), &ctx);
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(collect_delta_batches(&mut rx).is_empty());
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        let batches = collect_delta_batches(&mut rx);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas[0].action, BookAction::Clear);
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
    }

    #[rstest]
    fn integrity_snapshot_rejection_retains_incremental_high_water(
        #[values(false, true)] effective: bool,
        #[values(0, 10)] timeout_secs: u64,
        #[values(false, true)] reset_integrity: bool,
    ) {
        let (mut ctx, mut rx, instrument_id, snapshot) = integrity_context(effective);
        collect_delta_batches(&mut rx);
        ctx.book_snapshot_timeout = Duration::from_secs(timeout_secs);
        handle_market_message(integrity_change(&snapshot, "0.4", "17", "opaque"), &ctx);
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);

        if reset_integrity {
            ctx.subscriptions.book_integrity.lock().clear();
        }

        ctx.subscriptions.book_sync.seed_pending_snapshots(
            &ctx.subscriptions.active_delta_subs,
            &[instrument_id],
            Duration::from_secs(60),
            Instant::now(),
        );
        let mut rejected = snapshot.clone();
        rejected.timestamp = "1700000003000".to_string();
        handle_market_message(MarketWsMessage::Book(rejected), &ctx);
        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));
        handle_market_message(
            integrity_change(&snapshot, "0.4", "11", snapshot.hash.as_deref().unwrap()),
            &ctx,
        );
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        assert!(collect_delta_batches(&mut rx).is_empty());
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        let mut replacement = snapshot;
        replacement.timestamp = "1700000004000".to_string();
        replacement.bids[0].size = "19".to_string();
        hash_snapshot(&mut replacement);
        handle_market_message(MarketWsMessage::Book(replacement), &ctx);
        let batches = collect_delta_batches(&mut rx);

        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas[0].action, BookAction::Clear);
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .bids_as_map(None)
                .into_iter()
                .collect::<Vec<_>>(),
            vec![
                ("0.5".parse().unwrap(), "23".parse().unwrap()),
                ("0.4".parse().unwrap(), "19".parse().unwrap())
            ]
        );
    }

    #[rstest]
    fn integrity_distinct_hash_groups_preserve_crossing_normalization(
        #[values(false, true)] effective: bool,
    ) {
        let (ctx, mut rx, instrument_id, snapshot) = integrity_context(effective);
        let mut consumer = OrderBook::new(instrument_id, BookType::L2_MBP);
        consumer
            .apply_deltas(&collect_delta_batches(&mut rx)[0])
            .unwrap();

        let MarketWsMessage::PriceChange(mut change) =
            integrity_change(&snapshot, "0.75", "17", "first")
        else {
            unreachable!()
        };

        change.price_changes[0].best_bid = Some("0.75".to_string());
        change.price_changes[0].best_ask = Some("0.8".to_string());
        let mut removal = change.price_changes[0].clone();
        removal.size = "0".to_string();
        removal.hash = "second".to_string();
        removal.best_bid = Some("0.5".to_string());
        change.price_changes.push(removal);
        handle_market_message(MarketWsMessage::PriceChange(change), &ctx);
        let batches = collect_delta_batches(&mut rx);

        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].deltas.len(), 2);
        assert_eq!(batches[0].deltas[1].action, BookAction::Delete);
        assert_eq!(batches[0].deltas[1].order.price, Price::from("0.70"));
        assert_eq!(batches[1].deltas.len(), 1);

        for batch in &batches {
            consumer.apply_deltas(batch).unwrap();
        }

        assert_eq!(
            consumer.asks_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![("0.8".parse().unwrap(), "41".parse().unwrap())]
        );
        assert_eq!(
            consumer.bids_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![
                ("0.5".parse().unwrap(), "23".parse().unwrap()),
                ("0.4".parse().unwrap(), "11".parse().unwrap())
            ]
        );
        assert_eq!(
            consumer.asks_as_map(None),
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .asks_as_map(None)
        );
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
    }

    #[rstest]
    #[case::snapshot(true)]
    #[case::incremental(false)]
    fn integrity_missing_hash_does_not_interrupt_verified_baseline(#[case] snapshot_event: bool) {
        let (ctx, mut rx, instrument_id, mut snapshot) = integrity_context(false);
        collect_delta_batches(&mut rx);
        snapshot.hash = None;
        let message = if snapshot_event {
            MarketWsMessage::Book(snapshot)
        } else {
            integrity_change(&snapshot, "0.4", "17", "")
        };

        handle_market_message(message, &ctx);
        let batches = collect_delta_batches(&mut rx);

        assert_eq!(batches.len(), 1);
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(ctx.subscriptions.order_books.contains_key(&instrument_id));
    }

    #[rstest]
    fn integrity_malformed_change_recovers_without_publishing_partial_group(
        #[values(false, true)] effective: bool,
        #[values(false, true)] reseeded: bool,
    ) {
        let (ctx, mut rx, instrument_id, mut snapshot) = integrity_context(effective);
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
        ctx.subscriptions.book_sync.seed_pending_snapshots(
            &ctx.subscriptions.active_delta_subs,
            &[instrument_id],
            Duration::from_secs(60),
            Instant::now(),
        );
        snapshot.timestamp = "1700000002000".to_string();
        snapshot.bids[0].size = "17".to_string();
        hash_snapshot(&mut snapshot);
        if reseeded {
            let ts_event = parse_timestamp_ms(&snapshot.timestamp).unwrap();
            let mut integrity =
                BookIntegrity::expect_tick(Price::from("0.01").as_decimal(), ts_event);
            integrity.record_publication(ts_event);
            integrity.accept_snapshot(ts_event, true, None);
            ctx.subscriptions
                .book_integrity
                .lock()
                .insert(instrument_id, integrity);
        }

        let MarketWsMessage::PriceChange(mut changes) =
            integrity_change(&snapshot, "0.4", "17", snapshot.hash.as_deref().unwrap())
        else {
            unreachable!("integrity_change must return a price change message");
        };

        let mut malformed = changes.price_changes[0].clone();
        malformed.price = "invalid".to_string();
        malformed.side = PolymarketOrderSide::Sell;
        malformed.size = "0".to_string();
        changes.price_changes.push(malformed);
        handle_market_message(MarketWsMessage::PriceChange(changes), &ctx);

        assert!(rx.try_recv().is_err());
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));

        snapshot.timestamp = "1700000003000".to_string();
        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        let batches = collect_delta_batches(&mut rx);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas[0].action, BookAction::Clear);
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .bids_as_map(None)[&rust_decimal::Decimal::new(4, 1)],
            rust_decimal::Decimal::from(17),
        );
    }

    #[rstest]
    fn integrity_crossing_preserves_normalized_deletions(#[values(false, true)] effective: bool) {
        let (ctx, mut rx, instrument_id, snapshot) = integrity_context(effective);
        let mut consumer = OrderBook::new(instrument_id, BookType::L2_MBP);
        consumer
            .apply_deltas(&collect_delta_batches(&mut rx)[0])
            .unwrap();
        let mut final_snapshot = snapshot.clone();
        final_snapshot.timestamp = "1700000002000".to_string();
        final_snapshot.bids = vec![level("0.4", "13"), level("0.5", "23"), level("0.75", "17")];
        final_snapshot.asks = vec![level("0.8", "41")];
        hash_snapshot(&mut final_snapshot);
        let hash = final_snapshot.hash.as_deref().unwrap();
        let mut crossing = integrity_change(&snapshot, "0.75", "17", hash);

        let MarketWsMessage::PriceChange(change) = &mut crossing else {
            unreachable!()
        };

        change.price_changes[0].best_bid = Some("0.75".to_string());
        change.price_changes[0].best_ask = Some("0.8".to_string());
        handle_market_message(crossing, &ctx);
        let mut batches = collect_delta_batches(&mut rx);
        handle_market_message(integrity_change(&snapshot, "0.4", "13", hash), &ctx);
        batches.extend(collect_delta_batches(&mut rx));
        assert_eq!(batches.len(), 2);
        assert_eq!(
            batches
                .iter()
                .flat_map(|batch| &batch.deltas)
                .map(|delta| delta.action)
                .collect::<Vec<_>>(),
            vec![BookAction::Update, BookAction::Delete, BookAction::Update]
        );
        assert_eq!(
            batches
                .iter()
                .flat_map(|batch| &batch.deltas)
                .map(|delta| delta.flags)
                .collect::<Vec<_>>(),
            vec![0, RecordFlag::F_LAST as u8, RecordFlag::F_LAST as u8]
        );
        assert_eq!(batches[0].deltas[1].order.price, Price::from("0.70"));
        assert_eq!(batches[0].deltas[1].order.size, Quantity::from("0.00"));

        for batch in &batches {
            consumer.apply_deltas(batch).unwrap();
        }

        assert_eq!(
            consumer.bids_as_map(None),
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .bids_as_map(None)
        );
        assert_eq!(
            consumer.asks_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![("0.8".parse().unwrap(), "41".parse().unwrap())]
        );
    }

    #[rstest]
    fn integrity_changed_trade_metadata_does_not_require_snapshot(
        #[values(false, true)] effective: bool,
    ) {
        let (ctx, mut rx, instrument_id, snapshot) = integrity_context(effective);
        collect_delta_batches(&mut rx);
        let mut changed = snapshot.clone();
        changed.timestamp = "1700000002000".to_string();
        changed.last_trade_price = Some("0.090".to_string());
        changed.bids[0].size = "17".to_string();
        hash_snapshot(&mut changed);
        handle_market_message(
            integrity_change(&snapshot, "0.4", "17", changed.hash.as_deref().unwrap()),
            &ctx,
        );
        let batches = collect_delta_batches(&mut rx);

        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas[0].order.size, Quantity::from("17.00"));
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
    }

    #[rstest]
    fn integrity_unsubscribe_resets_timestamp_before_resubscribe() {
        let (ctx, mut rx, instrument_id, snapshot) = integrity_context(false);
        collect_delta_batches(&mut rx);
        handle_market_message(integrity_change(&snapshot, "0.4", "17", "unresolved"), &ctx);
        let updates = collect_delta_batches(&mut rx);
        ctx.subscriptions.unsubscribe(
            instrument_id,
            crate::data::subscriptions::SubscriptionKind::Deltas,
        );
        assert!(
            !ctx.subscriptions
                .book_integrity
                .lock()
                .contains_key(&instrument_id)
        );
        assert!(
            ctx.subscriptions
                .add_delta_subscription_intent(instrument_id, false)
        );
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        let batches = collect_delta_batches(&mut rx);

        assert_eq!(updates.len(), 1);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas[0].action, BookAction::Clear);
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
    }

    #[rstest]
    fn integrity_large_unverifiable_batch_publishes_without_pending_growth() {
        let (ctx, mut rx, instrument_id, snapshot) = integrity_context(false);
        collect_delta_batches(&mut rx);

        let MarketWsMessage::PriceChange(mut change) =
            integrity_change(&snapshot, "0.4", "17", "unresolved")
        else {
            unreachable!()
        };

        change.price_changes = vec![change.price_changes[0].clone(); 4097];
        handle_market_message(MarketWsMessage::PriceChange(change), &ctx);
        let batches = collect_delta_batches(&mut rx);

        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas.len(), 4097);
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(ctx.subscriptions.order_books.contains_key(&instrument_id));
    }

    #[rstest]
    fn integrity_captured_missing_removal_waits_for_fresh_snapshot(
        #[values(false, true)] effective: bool,
    ) {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../test_data/ws_market_book_integrity.json"
        ))
        .unwrap();
        let events = fixture["missing_removal"]["events"].as_array().unwrap();
        let snapshot: PolymarketBookSnapshot = serde_json::from_value(events[0].clone()).unwrap();
        let (mut ctx, mut rx) = make_ws_ctx();
        ctx.compute_effective_deltas = effective;

        let instrument = seed_instrument_with_context(
            &ctx,
            snapshot.asset_id.as_str(),
            Price::from("0.001"),
            Quantity::from("0.000001"),
            SeedInstrumentContext {
                min_order_size: fixture["min_order_size"].as_str(),
                neg_risk: fixture["neg_risk"].as_bool(),
                ..SeedInstrumentContext::default()
            },
        );

        let instrument_id = instrument.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);

        for event in &events[1..] {
            let change: PolymarketQuotes = serde_json::from_value(event.clone()).unwrap();
            handle_market_message(MarketWsMessage::PriceChange(change), &ctx);
        }

        assert!(!collect_delta_batches(&mut rx).is_empty());
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .bids_as_map(None)[&"0.152".parse::<rust_decimal::Decimal>().unwrap()],
            "31".parse::<rust_decimal::Decimal>().unwrap()
        );
        let replacement: PolymarketBookSnapshot =
            serde_json::from_value(fixture["missing_removal"]["replacement"].clone()).unwrap();
        // The captured independent replacement predates the final published incremental.
        let mut stale_replacement = replacement;
        handle_market_message(MarketWsMessage::Book(stale_replacement.clone()), &ctx);
        assert!(collect_delta_batches(&mut rx).is_empty());
        stale_replacement.timestamp = "1792651539776".to_string();
        stale_replacement.min_order_size = fixture["min_order_size"].as_str().map(str::to_string);
        stale_replacement.neg_risk = fixture["neg_risk"].as_bool();
        hash_snapshot(&mut stale_replacement);
        handle_market_message(MarketWsMessage::Book(stale_replacement), &ctx);
        let batches = collect_delta_batches(&mut rx);
        assert_eq!(batches.len(), 1);

        if !effective {
            assert_eq!(batches[0].deltas[0].action, BookAction::Clear);
        }

        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(
            !ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .bids_as_map(None)
                .contains_key(&"0.152".parse::<rust_decimal::Decimal>().unwrap())
        );
    }

    #[rstest]
    fn integrity_captured_stale_snapshot_cannot_restore_deleted_ask(
        #[values(false, true)] effective: bool,
    ) {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../test_data/ws_market_book_integrity.json"
        ))
        .unwrap();
        let snapshot: PolymarketBookSnapshot =
            serde_json::from_value(fixture["stale_snapshot"]["snapshot"].clone()).unwrap();
        let change: PolymarketQuotes =
            serde_json::from_value(fixture["stale_snapshot"]["newer_delete"].clone()).unwrap();
        let (mut ctx, mut rx) = make_ws_ctx();
        ctx.compute_effective_deltas = effective;

        let instrument = seed_instrument_with_context(
            &ctx,
            snapshot.asset_id.as_str(),
            Price::from("0.001"),
            Quantity::from("0.000001"),
            SeedInstrumentContext {
                min_order_size: fixture["min_order_size"].as_str(),
                neg_risk: fixture["neg_risk"].as_bool(),
                ..SeedInstrumentContext::default()
            },
        );

        let instrument_id = instrument.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
        handle_market_message(MarketWsMessage::PriceChange(change), &ctx);
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        assert!(collect_delta_batches(&mut rx).is_empty());
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .best_ask_price(),
            Some(Price::from("0.288"))
        );
    }

    #[rstest]
    fn integrity_captured_lagging_dump_preserves_verified_updates(
        #[values(false, true)] effective: bool,
    ) {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../test_data/ws_market_book_integrity.json"
        ))
        .unwrap();
        let captured = &fixture["lagging_dump"];
        let snapshot: PolymarketBookSnapshot =
            serde_json::from_value(captured["snapshot"].clone()).unwrap();
        let newer: PolymarketQuotes =
            serde_json::from_value(captured["newer_update"].clone()).unwrap();
        let (mut ctx, mut rx) = make_ws_ctx();
        ctx.compute_effective_deltas = effective;

        let instrument = seed_instrument_with_context(
            &ctx,
            snapshot.asset_id.as_str(),
            Price::from("0.01"),
            Quantity::from("0.000001"),
            SeedInstrumentContext {
                min_order_size: fixture["min_order_size"].as_str(),
                neg_risk: fixture["neg_risk"].as_bool(),
                ..SeedInstrumentContext::default()
            },
        );

        let instrument_id = instrument.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
        handle_market_message(MarketWsMessage::PriceChange(newer), &ctx);
        assert_eq!(collect_delta_batches(&mut rx).len(), 1);
        let baseline = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .unwrap()
            .clone();
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        assert!(collect_delta_batches(&mut rx).is_empty());
        let following = captured["following_updates"].as_array().unwrap();
        assert_eq!(following.len(), 2);

        for event in following {
            let message: MarketWsMessage = serde_json::from_value(event.clone()).unwrap();
            handle_market_message(message, &ctx);
            assert_eq!(collect_delta_batches(&mut rx).len(), 1);
            assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
            let integrity = ctx.subscriptions.book_integrity.lock();
            assert!(integrity[&instrument_id].snapshot_verified());
        }

        let book = ctx.subscriptions.order_books.get(&instrument_id).unwrap();
        assert_eq!(book.bids_as_map(None), baseline.bids_as_map(None));
        assert_eq!(book.asks_as_map(None), baseline.asks_as_map(None));
        assert_eq!(
            book.asks_as_map(None)[&rust_decimal::Decimal::new(7, 2)],
            rust_decimal::Decimal::new(6_991_471, 1),
        );
    }

    fn integrity_change(
        snapshot: &PolymarketBookSnapshot,
        price: &str,
        size: &str,
        hash: &str,
    ) -> MarketWsMessage {
        MarketWsMessage::PriceChange(PolymarketQuotes {
            market: snapshot.market,
            timestamp: "1700000002000".to_string(),
            price_changes: vec![PolymarketQuote {
                asset_id: snapshot.asset_id,
                price: price.to_string(),
                size: size.to_string(),
                side: PolymarketOrderSide::Buy,
                hash: hash.to_string(),
                epoch: None,
                seq: None,
                best_bid: None,
                best_ask: None,
            }],
        })
    }

    #[rstest]
    fn snapshot_hash_mismatch_with_armed_deadline_accepts_valid_replay_without_resubscribe() {
        let valid: PolymarketBookSnapshot = serde_json::from_str(include_str!(
            "../../test_data/ws_book_snapshot_captured.json"
        ))
        .unwrap();
        let asset_id = valid.asset_id.as_str();
        let (mut ctx, mut data_rx) = make_ws_ctx();

        let instrument = seed_instrument_with_context(
            &ctx,
            asset_id,
            Price::from("0.01"),
            Quantity::from("0.000001"),
            SeedInstrumentContext {
                min_order_size: Some("5"),
                neg_risk: Some(false),
                ..SeedInstrumentContext::default()
            },
        );

        let instrument_id = instrument.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.subscriptions.ws_client =
            crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(
                ws_tx,
                &[asset_id],
            );
        let now = Instant::now();
        let timeout = Duration::from_secs(10);
        assert!(ctx.subscriptions.book_sync.seed_missing_snapshot(
            &ctx.subscriptions.active_delta_subs,
            instrument_id,
            timeout,
            now,
        ));

        let mut divergent = valid.clone();
        divergent.bids[0].size = "3149725.71".to_string();
        handle_market_message(MarketWsMessage::Book(divergent), &ctx);

        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));
        assert!(data_rx.try_recv().is_err());

        handle_market_message(MarketWsMessage::Book(valid.clone()), &ctx);
        let events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        let [DataEvent::Data(NautilusData::BookDeltas(deltas))] = events.as_slice() else {
            panic!("expected one valid snapshot, received {events:?}");
        };

        let expected = parse_book_snapshot(
            &valid,
            instrument_id,
            instrument.price_precision(),
            instrument.size_precision(),
            deltas.ts_init,
        )
        .unwrap();

        assert_eq!(**deltas, expected);
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(
            ctx.subscriptions
                .book_sync
                .take_expired_snapshots(&AHashSet::from_iter([instrument_id]), now + timeout)
                .is_empty()
        );
        assert!(matches!(
            ws_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    // A replacement attempt waiting on its snapshot fails at once instead of at its deadline
    #[rstest]
    fn snapshot_hash_mismatch_rejects_waiting_recovery_attempt() {
        let valid: PolymarketBookSnapshot = serde_json::from_str(include_str!(
            "../../test_data/ws_book_snapshot_captured.json"
        ))
        .expect("captured snapshot should deserialize");
        let asset_id = valid.asset_id.as_str();
        let (ctx, mut data_rx) = make_ws_ctx();

        let inst = seed_instrument_with_context(
            &ctx,
            asset_id,
            Price::from("0.01"),
            Quantity::from("0.000001"),
            SeedInstrumentContext {
                min_order_size: Some("5"),
                neg_risk: Some(false),
                ..SeedInstrumentContext::default()
            },
        );

        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
            .unwrap();
        assert!(recovery.begin_replacement());
        recovery.gate.open();
        let mut divergent = valid.clone();
        divergent.bids[0].size = "3149725.71".to_string();
        let expected_message = verify_book_snapshot_hash(&divergent, Some("5"), Some(false))
            .unwrap_err()
            .to_string();

        handle_market_message(MarketWsMessage::Book(divergent), &ctx);

        assert!(matches!(
            &*recovery.outcome.borrow(),
            BookRecoveryOutcome::Rejected(PolymarketWsError::InvalidSnapshot(message))
            if *message == expected_message
        ));
        assert!(recovery.is_running());
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    fn integrity_incomplete_initial_snapshot_preimage_resumes_deltas() {
        let mut snapshot: PolymarketBookSnapshot = serde_json::from_str(include_str!(
            "../../test_data/ws_book_snapshot_captured.json"
        ))
        .expect("captured snapshot should deserialize");
        snapshot.tick_size = None;
        snapshot.last_trade_price = None;

        let asset_id = snapshot.asset_id.as_str();
        let (ctx, mut data_rx) = make_ws_ctx();

        let instrument = seed_instrument_with_context(
            &ctx,
            asset_id,
            Price::from("0.01"),
            Quantity::from("0.000001"),
            SeedInstrumentContext {
                min_order_size: Some("5"),
                neg_risk: Some(false),
                ..SeedInstrumentContext::default()
            },
        );

        let instrument_id = instrument.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        ctx.subscriptions.active_quote_subs.insert(instrument_id);
        ctx.subscriptions.book_sync.request_recovery_if_subscribed(
            &ctx.subscriptions.active_delta_subs,
            instrument_id,
            Instant::now(),
        );

        // Polymarket sends bids ascending and asks descending, so best-of-book is last
        let expected_top = (
            snapshot
                .bids
                .last()
                .map(|level| Price::from(level.price.as_str())),
            snapshot
                .asks
                .last()
                .map(|level| Price::from(level.price.as_str())),
        );

        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);

        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .map(|book| (book.best_bid_price(), book.best_ask_price())),
            Some(expected_top)
        );
        assert!(ctx.subscriptions.last_quotes.contains_key(&instrument_id));
        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            DataEvent::Data(NautilusData::BookDeltas(_))
        ));
        assert!(matches!(events[1], DataEvent::Data(NautilusData::Quote(_))));
    }

    #[rstest]
    #[case::invalid_price("abc", "1700000000000", "Book snapshot could not be applied")]
    #[case::invalid_timestamp(
        "0.50",
        "18446744073709551615",
        "Timestamp overflow for '18446744073709551615'"
    )]
    fn pending_persists_when_snapshot_fails_to_seed(
        #[case] price: &str,
        #[case] timestamp: &str,
        #[case] expected_error: &str,
    ) {
        let asset_id_str = "0xTOKEN5";
        let market = "0xMARKET";

        let (ctx, mut data_rx) = make_ws_ctx();
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
            .unwrap();
        assert!(recovery.begin_replacement());
        recovery.gate.open();

        let MarketWsMessage::Book(mut snapshot) =
            make_snapshot(market, asset_id_str, &[(price, "5")])
        else {
            panic!("expected book snapshot");
        };

        snapshot.timestamp = timestamp.to_string();
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);

        assert!(matches!(
            &*recovery.outcome.borrow(),
            BookRecoveryOutcome::Rejected(PolymarketWsError::InvalidSnapshot(message))
            if message == expected_error
        ));
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert!(
            !events.iter().any(|e| matches!(e, DataEvent::Data(_))),
            "unusable snapshot must not emit Data events: {events:?}",
        );
    }

    #[rstest]
    #[tokio::test]
    async fn repeated_unusable_snapshot_requests_one_recovery_episode() {
        if super::super::test_logging::run_in_isolated_process() {
            return;
        }

        let _capture = super::super::test_logging::capture_logs().await;
        let asset_id = "0xTOKEN_EMPTY_LOOP";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        let inst = seed_instrument(&ctx, asset_id, Price::from("0.01"), Quantity::from("0.01"));
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        // Keep the token owned so the replacement send succeeds like
        // production; every recovery episode then emits one resubscribe.
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.subscriptions.ws_client =
            crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(
                ws_tx,
                &[asset_id],
            );

        // An empty book is a usable snapshot; use an unparsable level so the
        // snapshot stays unusable.
        let unusable = || make_snapshot(market, asset_id, &[("abc", "5")]);

        handle_market_message(unusable(), &ctx);

        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(ctx.subscriptions.active_delta_subs.contains(&instrument_id));
        assert!(
            ctx.subscriptions
                .book_sync
                .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
                .is_none(),
            "first unusable snapshot must own recovery"
        );

        // The owned episode resubscribes once; wait for its send.
        let first = tokio::time::timeout(StdDuration::from_secs(5), async {
            loop {
                if let Ok(cmd) = ws_rx.try_recv() {
                    return cmd;
                }

                tokio::time::sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .expect("recovery should resubscribe");

        assert!(matches!(
            first,
            crate::websocket::handler::HandlerCommand::CycleMarketSubscription { .. }
        ));

        // A repeat of the same unusable snapshot must stay inside that
        // episode instead of minting a fresh budget and resubscribing again.
        handle_market_message(unusable(), &ctx);
        tokio::time::sleep(StdDuration::from_millis(200)).await;

        let mut extra_resubscribes = 0;
        while ws_rx.try_recv().is_ok() {
            extra_resubscribes += 1;
        }

        assert_eq!(
            extra_resubscribes, 0,
            "repeat unusable snapshot must not resubscribe again"
        );
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(ctx.subscriptions.active_delta_subs.contains(&instrument_id));
        assert!(
            ctx.subscriptions
                .book_sync
                .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
                .is_none(),
            "original episode must still own recovery"
        );
        assert!(
            data_rx.try_recv().is_err(),
            "unusable snapshots must not emit Data events"
        );

        let logs = super::super::test_logging::messages();
        let errors: Vec<_> = logs
            .iter()
            .filter(|(level, _)| *level == log::Level::Error)
            .map(|(_, message)| message.as_str())
            .collect();
        let expected_error = format!(
            "Failed to parse book snapshot for {instrument_id}: Invalid price 'abc': invalid decimal significand"
        );
        assert_eq!(
            errors,
            vec![expected_error.as_str(), expected_error.as_str()]
        );
        assert!(logs.iter().any(|(level, message)| {
            *level == log::Level::Debug
                && message
                    == &format!(
                        "Resyncing book for {instrument_id} after snapshot application failure"
                    )
        }));
    }

    #[rstest]
    fn wire_faithful_repeat_snapshot_reemits_full_batch() {
        let asset_id_str = "0xTOKEN-EFF6";
        let market = "0xMARKET";

        let (ctx, mut data_rx) = make_ws_ctx();
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        let levels = [("0.45", "5"), ("0.49", "10"), ("0.51", "8"), ("0.55", "12")];
        handle_market_message(make_snapshot(market, asset_id_str, &levels), &ctx);

        while data_rx.try_recv().is_ok() {}

        handle_market_message(make_snapshot(market, asset_id_str, &levels), &ctx);

        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);

        let deltas = &batches[0].deltas;
        assert_eq!(deltas.len(), 5);
        assert_eq!(deltas[0].action, BookAction::Clear);
        assert!(
            deltas
                .iter()
                .all(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
            "wire-faithful emission must keep F_SNAPSHOT on every record: {deltas:?}",
        );

        let book = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("book entry");
        assert_eq!(book.best_bid_price(), Some(Price::from("0.49")));
        assert_eq!(book.best_ask_price(), Some(Price::from("0.51")));
    }

    #[rstest]
    fn snapshot_during_replacement_send_is_dropped_without_side_effects() {
        let (ctx, mut data_rx) = make_ws_ctx();
        let asset_id = "0xTOKEN_SEND";
        let market = "0xMARKET";
        let inst = seed_instrument(&ctx, asset_id, Price::from("0.01"), Quantity::from("1"));
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
            .unwrap();
        assert!(recovery.begin_replacement());

        handle_market_message(
            make_snapshot(
                market,
                asset_id,
                &[("0.50", "10"), ("0.54", "5"), ("0.56", "8"), ("0.59", "12")],
            ),
            &ctx,
        );

        assert!(
            data_rx.try_recv().is_err(),
            "obsolete snapshot must not emit"
        );
        assert!(
            !ctx.subscriptions.order_books.contains_key(&instrument_id),
            "obsolete snapshot must not seed the book"
        );
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(matches!(
            *recovery.outcome.borrow(),
            BookRecoveryOutcome::Pending
        ));
    }

    #[rstest]
    fn book_reconnect_resets_shard_books_and_arms_snapshot_deadlines() {
        let (mut ctx, _data_rx) = make_ws_ctx();
        let token_a = "0xTOKEN_SHARD_A";
        let token_b = "0xTOKEN_SHARD_B";
        let token_c = "0xTOKEN_SHARD_C";
        let id_a = seed_instrument(&ctx, token_a, Price::from("0.01"), Quantity::from("1")).id();
        let id_b = seed_instrument(&ctx, token_b, Price::from("0.01"), Quantity::from("1")).id();
        let id_c = seed_instrument(&ctx, token_c, Price::from("0.01"), Quantity::from("1")).id();
        ctx.subscriptions.active_delta_subs.insert(id_a);
        ctx.subscriptions.active_delta_subs.insert(id_c);

        {
            let mut integrity = ctx.subscriptions.book_integrity.lock();
            for id in [id_a, id_b, id_c] {
                integrity.entry(id).or_default();
            }
        }

        ctx.subscriptions
            .order_books
            .insert(id_a, OrderBook::new(id_a, BookType::L2_MBP));
        ctx.subscriptions
            .order_books
            .insert(id_b, OrderBook::new(id_b, BookType::L2_MBP));
        ctx.subscriptions
            .order_books
            .insert(id_c, OrderBook::new(id_c, BookType::L2_MBP));

        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.subscriptions.ws_client =
            crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(
                ws_tx,
                &[token_a, token_b],
            );

        // PRIMARY_SHARD_ID (0): `test_single_shard` owns its tokens on the primary shard.
        handle_ws_message(PolymarketWsMessage::Reconnected { shard_id: Some(0) }, &ctx);

        // Assigned + subscribed: book dropped, gated, deadline armed.
        assert!(!ctx.subscriptions.order_books.contains_key(&id_a));
        assert!(ctx.subscriptions.book_sync.book_gated(id_a));
        // Assigned but unsubscribed: untouched.
        assert!(ctx.subscriptions.order_books.contains_key(&id_b));
        assert!(!ctx.subscriptions.book_sync.book_gated(id_b));
        // Subscribed but owned by another shard: untouched.
        assert!(ctx.subscriptions.order_books.contains_key(&id_c));
        assert!(!ctx.subscriptions.book_sync.book_gated(id_c));
        let retained = ctx
            .subscriptions
            .book_integrity
            .lock()
            .keys()
            .copied()
            .collect::<AHashSet<_>>();
        assert_eq!(retained, AHashSet::from_iter([id_b, id_c]));

        let filter = AHashSet::from_iter([id_a, id_b, id_c]);
        let expired = ctx
            .subscriptions
            .book_sync
            .take_expired_snapshots(&filter, Instant::now() + Duration::from_secs(11));

        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].instrument_id, id_a);
    }

    #[rstest]
    fn book_reconnect_without_shard_resets_all_active_delta_subs() {
        let (mut ctx, _data_rx) = make_ws_ctx();
        let token_a = "0xTOKEN_ALL_A";
        let token_b = "0xTOKEN_ALL_B";
        let token_c = "0xTOKEN_ALL_C";
        let id_a = seed_instrument(&ctx, token_a, Price::from("0.01"), Quantity::from("1")).id();
        let id_b = seed_instrument(&ctx, token_b, Price::from("0.01"), Quantity::from("1")).id();
        let id_c = seed_instrument(&ctx, token_c, Price::from("0.01"), Quantity::from("1")).id();
        ctx.subscriptions.active_delta_subs.insert(id_a);
        ctx.subscriptions.active_delta_subs.insert(id_c);
        ctx.subscriptions
            .order_books
            .insert(id_a, OrderBook::new(id_a, BookType::L2_MBP));
        ctx.subscriptions
            .order_books
            .insert(id_b, OrderBook::new(id_b, BookType::L2_MBP));
        ctx.subscriptions
            .order_books
            .insert(id_c, OrderBook::new(id_c, BookType::L2_MBP));

        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.subscriptions.ws_client =
            crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(
                ws_tx,
                &[token_a, token_b],
            );

        handle_ws_message(PolymarketWsMessage::Reconnected { shard_id: None }, &ctx);

        assert!(!ctx.subscriptions.order_books.contains_key(&id_a));
        assert!(ctx.subscriptions.book_sync.book_gated(id_a));
        assert!(!ctx.subscriptions.order_books.contains_key(&id_c));
        assert!(ctx.subscriptions.book_sync.book_gated(id_c));
        assert!(ctx.subscriptions.order_books.contains_key(&id_b));
        assert!(!ctx.subscriptions.book_sync.book_gated(id_b));

        let filter = AHashSet::from_iter([id_a, id_b, id_c]);
        let expired = ctx
            .subscriptions
            .book_sync
            .take_expired_snapshots(&filter, Instant::now() + Duration::from_secs(11));

        assert_eq!(expired.len(), 2);
        assert!(expired.iter().any(|s| s.instrument_id == id_a));
        assert!(expired.iter().any(|s| s.instrument_id == id_c));
    }

    #[rstest]
    fn book_reconnect_without_snapshot_timeout_gates_without_arming() {
        let (mut ctx, _data_rx) = make_ws_ctx();
        let asset_id = "2022";
        let inst = seed_instrument(&ctx, asset_id, Price::from("0.01"), Quantity::from("1"));
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        ctx.subscriptions.order_books.insert(
            instrument_id,
            OrderBook::new(instrument_id, BookType::L2_MBP),
        );
        ctx.book_snapshot_timeout = Duration::ZERO;

        handle_ws_message(PolymarketWsMessage::Reconnected { shard_id: None }, &ctx);

        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));

        let filter = AHashSet::from_iter([instrument_id]);
        assert!(
            ctx.subscriptions
                .book_sync
                .take_expired_snapshots(&filter, Instant::now() + Duration::from_secs(60))
                .is_empty(),
            "zero timeout must not arm a snapshot deadline"
        );
    }

    #[rstest]
    fn book_reconnect_unknown_shard_is_noop() {
        let (ctx, _data_rx) = make_ws_ctx();
        let asset_id = "0xTOKEN_UNKNOWN_SHARD";
        let inst = seed_instrument(&ctx, asset_id, Price::from("0.01"), Quantity::from("1"));
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        ctx.subscriptions.order_books.insert(
            instrument_id,
            OrderBook::new(instrument_id, BookType::L2_MBP),
        );

        handle_ws_message(
            PolymarketWsMessage::Reconnected {
                shard_id: Some(usize::MAX),
            },
            &ctx,
        );

        assert!(ctx.subscriptions.order_books.contains_key(&instrument_id));
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
    }

    #[rstest]
    #[tokio::test]
    async fn book_reconnect_monitor_recovers_missing_snapshot() {
        let (mut ctx, _data_rx) = make_ws_ctx();
        ctx.book_snapshot_timeout = Duration::from_millis(50);
        let asset_id = "0xTOKEN_MONITOR";
        let inst = seed_instrument(&ctx, asset_id, Price::from("0.01"), Quantity::from("1"));
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        ctx.subscriptions.order_books.insert(
            instrument_id,
            OrderBook::new(instrument_id, BookType::L2_MBP),
        );

        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.subscriptions.ws_client =
            crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(
                ws_tx,
                &[asset_id],
            );

        handle_ws_message(PolymarketWsMessage::Reconnected { shard_id: None }, &ctx);

        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));

        // No snapshot arrives, so the monitor must start recovery for the instrument.
        let cmd = tokio::time::timeout(StdDuration::from_secs(5), async {
            loop {
                if let Ok(cmd) = ws_rx.try_recv() {
                    return cmd;
                }

                tokio::time::sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .expect("monitor should recover missing snapshot");

        assert!(matches!(
            cmd,
            crate::websocket::handler::HandlerCommand::CycleMarketSubscription { asset_ids: ids, .. }
            if ids == vec![asset_id.to_string()]
        ));
        assert!(ctx.subscriptions.active_delta_subs.contains(&instrument_id));
        assert!(
            ctx.subscriptions
                .book_sync
                .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
                .is_none()
        );
    }

    #[rstest]
    #[tokio::test]
    async fn tick_size_change_requests_recovery_and_resubscribes() {
        if super::super::test_logging::run_in_isolated_process() {
            return;
        }

        let _capture = super::super::test_logging::capture_logs().await;
        let (mut ctx, _data_rx) = make_ws_ctx();
        let asset_id = "0xTOKEN_TICK_RECOVER";
        let market = "0xMARKET";
        let inst = seed_instrument(&ctx, asset_id, Price::from("0.001"), Quantity::from("0.01"));
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        // Keep the recovery-owned replacement send routable like production.
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.subscriptions.ws_client =
            crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(
                ws_tx,
                &[asset_id],
            );

        handle_market_message(make_tick_change(market, asset_id, "0.001", "0.01"), &ctx);

        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(ctx.subscriptions.active_delta_subs.contains(&instrument_id));
        assert!(
            ctx.subscriptions
                .book_sync
                .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
                .is_none(),
            "tick size change must own recovery"
        );

        // The owned recovery resubscribes the token to trigger a fresh snapshot.
        let cmd = tokio::time::timeout(StdDuration::from_secs(5), async {
            loop {
                if let Ok(cmd) = ws_rx.try_recv() {
                    return cmd;
                }

                tokio::time::sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .expect("recovery should resubscribe");

        assert!(matches!(
            cmd,
            crate::websocket::handler::HandlerCommand::CycleMarketSubscription { asset_ids: ids, .. }
            if ids == vec![asset_id.to_string()]
        ));

        let logs = super::super::test_logging::messages();
        assert!(logs.iter().any(|(level, message)| {
            *level == log::Level::Debug
                && message == &format!("Resyncing book for {instrument_id} after tick size change")
        }));
        assert!(
            !logs.iter().any(|(level, _)| *level == log::Level::Warn),
            "Unexpected WARN logs: {logs:?}",
        );
    }

    fn make_price_change_batch(
        market: &str,
        asset_id: &str,
        changes: &[(&str, PolymarketOrderSide, &str)],
    ) -> MarketWsMessage {
        MarketWsMessage::PriceChange(PolymarketQuotes {
            market: Ustr::from(market),
            price_changes: changes
                .iter()
                .map(|(price, side, size)| PolymarketQuote {
                    asset_id: Ustr::from(asset_id),
                    price: price.to_string(),
                    side: *side,
                    size: size.to_string(),
                    hash: String::new(),
                    epoch: None,
                    seq: None,
                    best_bid: None,
                    best_ask: None,
                })
                .collect(),
            timestamp: "1700000003000".to_string(),
        })
    }

    #[rstest]
    fn effective_deltas_first_snapshot_preserves_clear() {
        let asset_id_str = "0xTOKEN-EFF1";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions
            .add_delta_subscription_intent(instrument_id, true);

        let snap = make_snapshot(
            market,
            asset_id_str,
            &[("0.45", "5"), ("0.49", "10"), ("0.51", "8"), ("0.55", "12")],
        );
        handle_market_message(snap.clone(), &ctx);

        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);

        let MarketWsMessage::Book(snap) = snap else {
            panic!("expected book snapshot");
        };

        let expected = parse_book_snapshot(&snap, instrument_id, 2, 2, batches[0].ts_init).unwrap();
        assert_eq!(batches[0].instrument_id, expected.instrument_id);

        let fields = |delta: &OrderBookDelta| {
            (
                delta.instrument_id,
                delta.action,
                delta.order.side,
                delta.order.price,
                delta.order.size,
                delta.order.order_id,
                delta.flags,
                delta.sequence,
                delta.ts_event,
                delta.ts_init,
            )
        };

        assert_eq!(
            batches[0].deltas.iter().map(fields).collect::<Vec<_>>(),
            expected.deltas.iter().map(fields).collect::<Vec<_>>()
        );
        assert_eq!(batches[0].flags, expected.flags);
        assert_eq!(batches[0].sequence, expected.sequence);
        assert_eq!(batches[0].ts_event, expected.ts_event);
        assert_eq!(batches[0].ts_init, expected.ts_init);

        let book = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("book entry");
        assert_eq!(book.best_bid_price(), Some(Price::from("0.49")));
        assert_eq!(book.best_ask_price(), Some(Price::from("0.51")));
    }

    #[rstest]
    #[case::changed(&[("0.40", "7"), ("0.60", "11")])]
    #[case::empty(&[])]
    fn effective_deltas_resubscribe_replaces_consumer_book(#[case] prices: &[(&str, &str)]) {
        let asset_id_str = "0xTOKEN-EFF-RESUB";
        let market = "0xMARKET";
        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        let mut consumer = OrderBook::new(instrument_id, BookType::L2_MBP);
        ctx.subscriptions
            .add_delta_subscription_intent(instrument_id, true);
        handle_market_message(
            make_snapshot(market, asset_id_str, &[("0.49", "5"), ("0.51", "9")]),
            &ctx,
        );
        let first = collect_delta_batches(&mut data_rx);
        assert_eq!(first.len(), 1);
        consumer.apply_deltas(&first[0]).unwrap();
        assert_eq!(consumer.best_bid_price(), Some(Price::from("0.49")));
        assert_eq!(consumer.best_ask_price(), Some(Price::from("0.51")));

        ctx.subscriptions.unsubscribe(
            instrument_id,
            super::super::subscriptions::SubscriptionKind::Deltas,
        );
        ctx.subscriptions
            .add_delta_subscription_intent(instrument_id, true);
        handle_market_message(make_snapshot(market, asset_id_str, prices), &ctx);
        let second = collect_delta_batches(&mut data_rx);
        assert_eq!(second.len(), 1);
        consumer.apply_deltas(&second[0]).unwrap();

        let expected = |levels: &[(&str, &str)]| {
            levels
                .iter()
                .map(|(price, size)| {
                    (
                        price.parse::<rust_decimal::Decimal>().unwrap(),
                        size.parse::<rust_decimal::Decimal>().unwrap(),
                    )
                })
                .collect::<indexmap::IndexMap<_, _>>()
        };

        let (bids, asks) = prices.split_at(prices.len() / 2);
        let local = ctx.subscriptions.order_books.get(&instrument_id).unwrap();
        assert_eq!(consumer.bids_as_map(None), expected(bids));
        assert_eq!(consumer.asks_as_map(None), expected(asks));
        assert_eq!(local.bids_as_map(None), consumer.bids_as_map(None));
        assert_eq!(local.asks_as_map(None), consumer.asks_as_map(None));
        assert_eq!(second[0].deltas[0].action, BookAction::Clear);
        assert_eq!(
            second[0].deltas[0].flags & RecordFlag::F_SNAPSHOT as u8,
            RecordFlag::F_SNAPSHOT as u8
        );
        assert_eq!(
            second[0].deltas.last().unwrap().flags,
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
        );
    }

    #[rstest]
    fn effective_deltas_snapshot_diffs_against_preceding_price_change() {
        let asset_id_str = "0xTOKEN-EFF9";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        ctx.subscriptions.order_books.insert(
            instrument_id,
            OrderBook::new(instrument_id, BookType::L2_MBP),
        );

        // Open the delta gate without touching the manually seeded book so the
        // preceding price change still applies to an empty book.
        assert!(ctx.subscriptions.book_sync.record_snapshot_if_subscribed(
            &ctx.subscriptions.active_delta_subs,
            instrument_id,
            Instant::now(),
        ));

        handle_market_message(make_price_change(market, asset_id_str, "0.45", "20"), &ctx);

        while data_rx.try_recv().is_ok() {}

        let mut snapshot = make_snapshot(
            market,
            asset_id_str,
            &[("0.45", "5"), ("0.49", "10"), ("0.51", "8"), ("0.55", "12")],
        );

        let MarketWsMessage::Book(book_snapshot) = &mut snapshot else {
            unreachable!("make_snapshot must return a book message");
        };

        book_snapshot.timestamp = "1700000003000".to_string();
        handle_market_message(snapshot, &ctx);

        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);

        let batch = &batches[0];
        let ts_event = UnixNanos::from(1_700_000_003_000_000_000_u64);
        let ts_init = batch.ts_init;
        assert!(batch.deltas.iter().all(|delta| {
            delta.instrument_id == instrument_id
                && delta.order.order_id == 0
                && delta.sequence == 0
                && delta.ts_event == ts_event
                && delta.ts_init == ts_init
        }));

        let actual: Vec<_> = batch
            .deltas
            .iter()
            .map(|delta| {
                (
                    delta.action,
                    delta.order.side,
                    delta.order.price,
                    delta.order.size,
                    delta.flags,
                )
            })
            .collect();

        assert_eq!(
            actual,
            vec![
                (
                    BookAction::Add,
                    Some(OrderSide::Buy),
                    Price::from("0.49"),
                    Quantity::from("10.00"),
                    0,
                ),
                (
                    BookAction::Update,
                    Some(OrderSide::Buy),
                    Price::from("0.45"),
                    Quantity::from("5.00"),
                    0,
                ),
                (
                    BookAction::Add,
                    Some(OrderSide::Sell),
                    Price::from("0.51"),
                    Quantity::from("8.00"),
                    0,
                ),
                (
                    BookAction::Add,
                    Some(OrderSide::Sell),
                    Price::from("0.55"),
                    Quantity::from("12.00"),
                    RecordFlag::F_LAST as u8,
                ),
            ]
        );
    }

    #[rstest]
    fn effective_deltas_repeat_snapshot_emits_nothing() {
        let asset_id_str = "0xTOKEN-EFF2";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        let levels = [("0.45", "5"), ("0.49", "10"), ("0.51", "8"), ("0.55", "12")];
        handle_market_message(make_snapshot(market, asset_id_str, &levels), &ctx);

        while data_rx.try_recv().is_ok() {}

        handle_market_message(make_snapshot(market, asset_id_str, &levels), &ctx);

        let batches = collect_delta_batches(&mut data_rx);
        assert!(
            batches.is_empty(),
            "identical snapshot must not emit deltas: {batches:?}",
        );
    }

    #[rstest]
    fn repeat_snapshot_records_acceptance_despite_empty_diff() {
        let asset_id_str = "0xTOKEN-EFF-NOOP";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        let levels = [("0.45", "5"), ("0.49", "10"), ("0.51", "8"), ("0.55", "12")];
        handle_market_message(make_snapshot(market, asset_id_str, &levels), &ctx);

        while data_rx.try_recv().is_ok() {}

        assert_eq!(
            ctx.subscriptions.book_sync.request_recovery_if_subscribed(
                &ctx.subscriptions.active_delta_subs,
                instrument_id,
                Instant::now(),
            ),
            BookSequenceOutcome::Recover
        );

        handle_market_message(make_snapshot(market, asset_id_str, &levels), &ctx);

        let batches = collect_delta_batches(&mut data_rx);
        assert!(
            batches.is_empty(),
            "identical snapshot must not emit deltas: {batches:?}",
        );
        assert!(
            !ctx.subscriptions.book_sync.book_gated(instrument_id),
            "no-op snapshot must still record acceptance",
        );
    }

    #[rstest]
    fn rejected_snapshot_does_not_move_effective_baseline() {
        let asset_id_str = "0xTOKEN-EFF-REJ";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        let first = [("0.45", "5"), ("0.49", "10"), ("0.51", "8"), ("0.55", "12")];
        handle_market_message(make_snapshot(market, asset_id_str, &first), &ctx);

        while data_rx.try_recv().is_ok() {}

        // Close the send gate, then deliver a different snapshot: it must be
        // dropped without touching the baseline later diffs use.
        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
            .unwrap();
        assert!(recovery.begin_replacement());

        let second = [("0.44", "5"), ("0.48", "10"), ("0.52", "8"), ("0.56", "12")];
        handle_market_message(make_snapshot(market, asset_id_str, &second), &ctx);

        assert!(
            data_rx.try_recv().is_err(),
            "rejected snapshot must not emit"
        );
        let book = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("seeded book");
        assert_eq!(book.best_bid_price(), Some(Price::from("0.49")));
        assert_eq!(book.best_ask_price(), Some(Price::from("0.51")));
    }

    #[rstest]
    fn empty_snapshot_records_acceptance_without_recovery() {
        let asset_id_str = "0xTOKEN-EMPTY";
        let market = "0xMARKET";

        let (ctx, mut data_rx) = make_ws_ctx();
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        let empty: [(&str, &str); 0] = [];
        handle_market_message(make_snapshot(market, asset_id_str, &empty), &ctx);

        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas.len(), 1);
        assert_eq!(batches[0].deltas[0].action, BookAction::Clear);
        assert!(
            !ctx.subscriptions.book_sync.book_gated(instrument_id),
            "empty snapshot must record acceptance",
        );

        // Deltas flow against the accepted empty baseline.
        handle_market_message(make_price_change(market, asset_id_str, "0.50", "7"), &ctx);

        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
        assert!(
            ctx.subscriptions
                .book_sync
                .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
                .is_some(),
            "empty snapshot must not own recovery",
        );
    }

    #[rstest]
    fn rejected_snapshot_still_emits_quote() {
        let asset_id_str = "0xTOKEN-REJ-Q";
        let market = "0xMARKET";

        let (ctx, mut data_rx) = make_ws_ctx();
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        ctx.subscriptions.active_quote_subs.insert(instrument_id);

        // A replacement write in flight rejects the snapshot for deltas
        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
            .unwrap();
        assert!(recovery.begin_replacement());

        let levels = [("0.45", "5"), ("0.49", "10"), ("0.51", "8"), ("0.55", "12")];
        handle_market_message(make_snapshot(market, asset_id_str, &levels), &ctx);

        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, DataEvent::Data(NautilusData::BookDeltas(_)))),
            "rejected snapshot must not emit deltas: {events:?}",
        );

        let quotes: Vec<QuoteTick> = events
            .into_iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::Quote(quote)) => Some(quote),
                _ => None,
            })
            .collect();

        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].bid_price, Price::from("0.49"));
        assert_eq!(quotes[0].ask_price, Price::from("0.55"));
    }

    #[rstest]
    fn effective_deltas_preserve_price_change_and_update_snapshot_baseline() {
        let asset_id_str = "0xTOKEN-EFF3";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        handle_market_message(
            make_snapshot(
                market,
                asset_id_str,
                &[("0.45", "5"), ("0.49", "10"), ("0.51", "8"), ("0.55", "12")],
            ),
            &ctx,
        );

        while data_rx.try_recv().is_ok() {}

        let pc = make_price_change_batch(
            market,
            asset_id_str,
            &[
                ("0.49", PolymarketOrderSide::Buy, "20"),
                ("0.47", PolymarketOrderSide::Buy, "7"),
                ("0.45", PolymarketOrderSide::Buy, "0"),
            ],
        );
        handle_market_message(pc, &ctx);

        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);

        let batch = &batches[0];
        let ts_event = UnixNanos::from(1_700_000_003_000_000_000_u64);
        let ts_init = batch.ts_init;

        let actual: Vec<_> = batch
            .deltas
            .iter()
            .map(|delta| {
                (
                    delta.instrument_id,
                    delta.action,
                    delta.order.side,
                    delta.order.price,
                    delta.order.size,
                    delta.order.order_id,
                    delta.flags,
                    delta.sequence,
                    delta.ts_event,
                    delta.ts_init,
                )
            })
            .collect();

        assert_eq!(
            actual,
            vec![
                (
                    instrument_id,
                    BookAction::Update,
                    Some(OrderSide::Buy),
                    Price::from("0.49"),
                    Quantity::from("20.00"),
                    0,
                    0,
                    0,
                    ts_event,
                    ts_init,
                ),
                (
                    instrument_id,
                    BookAction::Update,
                    Some(OrderSide::Buy),
                    Price::from("0.47"),
                    Quantity::from("7.00"),
                    0,
                    0,
                    0,
                    ts_event,
                    ts_init,
                ),
                (
                    instrument_id,
                    BookAction::Delete,
                    Some(OrderSide::Buy),
                    Price::from("0.45"),
                    Quantity::from("0.00"),
                    0,
                    RecordFlag::F_LAST as u8,
                    0,
                    ts_event,
                    ts_init,
                ),
            ]
        );

        handle_market_message(
            make_snapshot(
                market,
                asset_id_str,
                &[("0.47", "7"), ("0.49", "20"), ("0.51", "8"), ("0.55", "12")],
            ),
            &ctx,
        );

        let batches = collect_delta_batches(&mut data_rx);
        assert!(
            batches.is_empty(),
            "matching snapshot must not repeat applied price changes: {batches:?}",
        );

        let book = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("book entry");
        assert_eq!(book.best_bid_price(), Some(Price::from("0.49")));
        assert_eq!(book.best_bid_size(), Some(Quantity::from("20.00")));
        assert_eq!(book.best_ask_price(), Some(Price::from("0.51")));
    }

    #[rstest]
    fn effective_deltas_snapshot_emits_exact_net_changes() {
        let asset_id_str = "0xTOKEN-EFF4";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        handle_market_message(
            make_snapshot(
                market,
                asset_id_str,
                &[("0.45", "5"), ("0.49", "10"), ("0.51", "8"), ("0.55", "12")],
            ),
            &ctx,
        );

        while data_rx.try_recv().is_ok() {}

        handle_market_message(
            make_snapshot(
                market,
                asset_id_str,
                &[("0.47", "7"), ("0.49", "20"), ("0.53", "9"), ("0.55", "12")],
            ),
            &ctx,
        );

        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);

        let batch = &batches[0];
        let ts_event = UnixNanos::from(1_700_000_000_000_000_000_u64);
        let ts_init = batch.ts_init;

        let actual: Vec<_> = batch
            .deltas
            .iter()
            .map(|delta| {
                (
                    delta.instrument_id,
                    delta.action,
                    delta.order.side,
                    delta.order.price,
                    delta.order.size,
                    delta.order.order_id,
                    delta.flags,
                    delta.sequence,
                    delta.ts_event,
                    delta.ts_init,
                )
            })
            .collect();

        assert_eq!(
            actual,
            vec![
                (
                    instrument_id,
                    BookAction::Update,
                    Some(OrderSide::Buy),
                    Price::from("0.49"),
                    Quantity::from("20.00"),
                    0,
                    0,
                    0,
                    ts_event,
                    ts_init,
                ),
                (
                    instrument_id,
                    BookAction::Add,
                    Some(OrderSide::Buy),
                    Price::from("0.47"),
                    Quantity::from("7.00"),
                    0,
                    0,
                    0,
                    ts_event,
                    ts_init,
                ),
                (
                    instrument_id,
                    BookAction::Add,
                    Some(OrderSide::Sell),
                    Price::from("0.53"),
                    Quantity::from("9.00"),
                    0,
                    0,
                    0,
                    ts_event,
                    ts_init,
                ),
                (
                    instrument_id,
                    BookAction::Delete,
                    Some(OrderSide::Buy),
                    Price::from("0.45"),
                    Quantity::from("5.00"),
                    0,
                    0,
                    0,
                    ts_event,
                    ts_init,
                ),
                (
                    instrument_id,
                    BookAction::Delete,
                    Some(OrderSide::Sell),
                    Price::from("0.51"),
                    Quantity::from("8.00"),
                    0,
                    RecordFlag::F_LAST as u8,
                    0,
                    ts_event,
                    ts_init,
                ),
            ]
        );

        let book = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("book entry");
        assert_eq!(book.best_bid_price(), Some(Price::from("0.49")));
        assert_eq!(book.best_bid_size(), Some(Quantity::from("20.00")));
        assert_eq!(book.best_ask_price(), Some(Price::from("0.53")));
        assert_eq!(book.best_ask_size(), Some(Quantity::from("9.00")));
    }

    #[rstest]
    fn effective_deltas_preserve_v1_delete_order() {
        let asset_id_str = "0xTOKEN-EFF8";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        handle_market_message(
            make_snapshot(
                market,
                asset_id_str,
                &[
                    ("0.43", "3"),
                    ("0.45", "5"),
                    ("0.47", "7"),
                    ("0.49", "9"),
                    ("0.51", "11"),
                    ("0.53", "13"),
                    ("0.55", "15"),
                    ("0.57", "17"),
                ],
            ),
            &ctx,
        );

        while data_rx.try_recv().is_ok() {}

        handle_market_message(
            make_snapshot(
                market,
                asset_id_str,
                &[("0.47", "7"), ("0.49", "9"), ("0.55", "15"), ("0.57", "17")],
            ),
            &ctx,
        );

        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);

        let batch = &batches[0];
        let ts_event = UnixNanos::from(1_700_000_000_000_000_000_u64);
        let ts_init = batch.ts_init;

        let actual: Vec<_> = batch
            .deltas
            .iter()
            .map(|delta| {
                (
                    delta.instrument_id,
                    delta.action,
                    delta.order,
                    delta.flags,
                    delta.sequence,
                    delta.ts_event,
                    delta.ts_init,
                )
            })
            .collect();

        assert_eq!(
            actual,
            vec![
                (
                    instrument_id,
                    BookAction::Delete,
                    BookOrder::new(
                        OrderSide::Buy,
                        Price::from("0.45"),
                        Quantity::from("5.00"),
                        0,
                    ),
                    0,
                    0,
                    ts_event,
                    ts_init,
                ),
                (
                    instrument_id,
                    BookAction::Delete,
                    BookOrder::new(
                        OrderSide::Buy,
                        Price::from("0.43"),
                        Quantity::from("3.00"),
                        0,
                    ),
                    0,
                    0,
                    ts_event,
                    ts_init,
                ),
                (
                    instrument_id,
                    BookAction::Delete,
                    BookOrder::new(
                        OrderSide::Sell,
                        Price::from("0.51"),
                        Quantity::from("11.00"),
                        0,
                    ),
                    0,
                    0,
                    ts_event,
                    ts_init,
                ),
                (
                    instrument_id,
                    BookAction::Delete,
                    BookOrder::new(
                        OrderSide::Sell,
                        Price::from("0.53"),
                        Quantity::from("13.00"),
                        0,
                    ),
                    RecordFlag::F_LAST as u8,
                    0,
                    ts_event,
                    ts_init,
                ),
            ]
        );
    }

    #[rstest]
    fn effective_deltas_tick_size_change_reseeds_wire_faithful_snapshot() {
        let asset_id_str = "0xTOKEN-EFF5";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.001"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        handle_market_message(
            make_snapshot(
                market,
                asset_id_str,
                &[
                    ("0.455", "5"),
                    ("0.499", "10"),
                    ("0.501", "8"),
                    ("0.555", "12"),
                ],
            ),
            &ctx,
        );

        while data_rx.try_recv().is_ok() {}

        // Pre-claim recovery so the tick below cannot spawn its async task: the
        // task runs on the shared runtime and would race this synchronous reseed
        // (the default test handle owns no tokens, so a scheduled task's failed
        // resubscribe leaves the snapshot gate closed and rejects the reseed). The
        // tick still gates through the owned claim, and the reseed below completes
        // that same episode.
        ctx.subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
            .expect("pre-claim recovery");

        handle_market_message(
            make_tick_change(market, asset_id_str, "0.001", "0.01"),
            &ctx,
        );

        while data_rx.try_recv().is_ok() {}

        let MarketWsMessage::Book(mut reseed) =
            make_snapshot(market, asset_id_str, &[("0.45", "5"), ("0.51", "8")])
        else {
            panic!("expected snapshot");
        };

        reseed.timestamp = "1700000002000".to_string();
        handle_market_message(MarketWsMessage::Book(reseed), &ctx);

        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);

        let deltas = &batches[0].deltas;
        assert_eq!(deltas.len(), 3);
        assert_eq!(deltas[0].action, BookAction::Clear);
        assert_eq!(deltas[0].flags, RecordFlag::F_SNAPSHOT as u8);
        assert_eq!(deltas[1].action, BookAction::Add);
        assert_eq!(deltas[1].order.side, Some(OrderSide::Buy));
        assert_eq!(deltas[1].order.price, Price::from("0.45"));
        assert_eq!(deltas[1].order.size, Quantity::from("5.00"));
        assert_eq!(deltas[1].flags, RecordFlag::F_SNAPSHOT as u8);
        assert_eq!(deltas[2].action, BookAction::Add);
        assert_eq!(deltas[2].order.side, Some(OrderSide::Sell));
        assert_eq!(deltas[2].order.price, Price::from("0.51"));
        assert_eq!(deltas[2].order.size, Quantity::from("8.00"));
        assert_eq!(
            deltas[2].flags,
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
        );

        let book = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("book entry");
        assert_eq!(book.best_bid_price(), Some(Price::from("0.45")));
        assert_eq!(book.best_ask_price(), Some(Price::from("0.51")));
    }

    #[rstest]
    fn effective_deltas_apply_failure_leaves_book_untouched() {
        let instrument_id = InstrumentId::from("0xTOKEN-EFF7.POLYMARKET");
        let other_id = InstrumentId::from("0xTOKEN-OTHER.POLYMARKET");
        let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

        let seed = OrderBookDeltas::new(
            instrument_id,
            vec![OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(OrderSide::Buy, Price::from("0.49"), Quantity::from("10"), 0),
                0,
                0,
                UnixNanos::from(1_u64),
                UnixNanos::from(1_u64),
            )],
        );

        let seeded = apply_snapshot_and_diff(&mut book, &seed).expect("seed applies");
        assert!(seeded.is_some());
        assert_eq!(book.best_bid_price(), Some(Price::from("0.49")));

        let mismatched = OrderBookDeltas::new(
            other_id,
            vec![OrderBookDelta::new(
                other_id,
                BookAction::Add,
                BookOrder::new(OrderSide::Buy, Price::from("0.51"), Quantity::from("8"), 0),
                0,
                0,
                UnixNanos::from(2_u64),
                UnixNanos::from(2_u64),
            )],
        );

        let result = apply_snapshot_and_diff(&mut book, &mismatched);

        assert!(result.is_err());
        assert_eq!(book.best_bid_price(), Some(Price::from("0.49")));
        assert_eq!(book.update_count, 1);
    }
}
