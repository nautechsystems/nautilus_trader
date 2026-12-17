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

//! WebSocket market-message dispatch for the Polymarket data client.
//!
//! A book delta subscription keeps a local book from its first accepted
//! snapshot. On the unsequenced feed, Polymarket reports a match as same-timestamp
//! `price_change` messages that send the taker's resting remainder before removing the levels
//! it consumed, while every message's `best_bid` / `best_ask` already reflect
//! the completed match. A batch that leaves the local book crossed therefore
//! also deletes the levels beyond those prices, and the venue's later removals
//! delete nothing. Sequenced batches apply the reported levels in wire order.
//!
//! For book-delta output, both modes enforce the retained timestamp mark.
//! A recovery snapshot can cover a withheld update by matching its non-empty hash.
//! Recovery cycles retain the mark. A reconnect or disconnect keeps the published timestamp
//! while a tick change awaits a replacement snapshot.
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
use dashmap::{DashMap, mapref::one::Ref};
use nautilus_common::{
    live::{
        dst::time::{Duration, Instant},
        sender::EventSender,
    },
    messages::DataEvent,
};
use nautilus_core::{AtomicMap, UnixNanos, time::AtomicTime};
#[cfg(test)]
use nautilus_live::task::TaskGroup;
use nautilus_live::task::TaskSpawner;
use nautilus_model::{
    data::{
        BookOrder, Data as NautilusData, InstrumentStatus, OrderBookDelta, OrderBookDeltas,
        QuoteTick,
    },
    enums::{BookAction, BookType, MarketStatusAction, OrderSide, RecordFlag},
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
    types::{Price, Quantity},
};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    NEW_MARKET_EMPTY_RECHECK_DELAY, NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS,
    effective_deltas::apply_snapshot_and_diff,
    instruments::{
        InstrumentUpdateState, SelectedInstrument, TokenMeta, apply_live_instrument,
        apply_live_instrument_locked, select_current_instrument,
    },
    runtime::is_instrument_expired_and_not_reported_open,
    spawn_task,
    tick_recovery::TickRecovery,
};
use crate::{
    book::{
        BookSequenceOutcome,
        integrity::{BookIntegrity, BookPosition, SnapshotRejection, prices_off_grid},
    },
    common::{
        consts::{MARKET_VERSION_KEY, SUPPORTED_MARKET_VERSION},
        parse::validate_outcome_ids,
    },
    filters::{InstrumentFilter, market_closed},
    http::{
        error::Error as HttpError, gamma::PolymarketGammaHttpClient,
        parse::rebuild_instrument_with_tick_size, query::GetGammaMarketsParams,
    },
    polybolt::PolymarketPolyBoltFeed,
    providers::{extract_condition_id, extract_token_id},
    resolve::{
        PendingResolution, PendingResolutionGuard, ResolveApplyResult, ResolveContext,
        ResolveWatchlist, StrictResolvedMarket, apply_condition_resolution_with_assets,
        request_resolution_markets, validate_ws_resolution,
    },
    websocket::{
        error::PolymarketWsError,
        messages::{
            MarketWsMessage, PolymarketBestBidAsk, PolymarketBookSnapshot,
            PolymarketMarketResolved, PolymarketNewMarket, PolymarketQuote, PolymarketQuotes,
            PolymarketTickSizeChange, PolymarketTrade, PolymarketWsMessage,
        },
        parse::{
            parse_book_deltas, parse_book_snapshot, parse_price, parse_quantity,
            parse_quote_from_best_bid_ask, parse_quote_from_price_change,
            parse_quote_from_snapshot, parse_timestamp_ms, parse_trade, verify_book_snapshot_hash,
        },
    },
};

struct NewMarketInflightGuard {
    inflight_keys: Arc<DashMap<String, ()>>,
    key: String,
}

impl NewMarketInflightGuard {
    fn new(inflight_keys: Arc<DashMap<String, ()>>, key: String) -> Self {
        Self { inflight_keys, key }
    }
}

impl Drop for NewMarketInflightGuard {
    fn drop(&mut self) {
        self.inflight_keys.remove(&self.key);
    }
}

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
fn is_terminal_condition(ctx: &WsMessageContext, instrument_id: InstrumentId) -> bool {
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

fn new_market_dedupe_key(nm: &PolymarketNewMarket) -> String {
    let condition_id = nm.condition_id.trim();
    if !condition_id.is_empty() {
        return format!("cond:{condition_id}");
    }

    let market_id = nm.market.trim();
    if !market_id.is_empty() {
        return format!("market:{market_id}");
    }

    format!("slug:{}", nm.slug.trim())
}

fn new_market_fetch_condition_id(nm: &PolymarketNewMarket) -> Option<String> {
    let condition_id = nm.condition_id.trim();
    if !condition_id.is_empty() {
        return Some(condition_id.to_string());
    }

    let market_id = nm.market.trim();
    if !market_id.is_empty() {
        return Some(market_id.to_string());
    }

    None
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
fn handle_book_reconnect(ctx: &WsMessageContext, shard_id: Option<usize>) {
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
fn start_book_recovery(ctx: &WsMessageContext, instrument_id: InstrumentId) {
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

fn handle_market_message(message: MarketWsMessage, ctx: &WsMessageContext) {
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
    let mut integrity = ctx.subscriptions.book_integrity.lock();
    if integrity
        .get(&instrument_id)
        .is_some_and(|state| state.is_retired_epoch(snap.epoch))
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

    let rejection = state.as_deref().and_then(|state| {
        state.snapshot_rejection(
            snap,
            ts_event,
            position,
            || matches!(verification.insert(verify()), Ok(true)),
            || {
                ctx.subscriptions.book_sync.book_gated(instrument_id)
                    || !ctx
                        .subscriptions
                        .book_sync
                        .has_accepted_snapshot(instrument_id)
            },
        )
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
            drop(integrity);
            reject_book_snapshot(
                ctx,
                instrument_id,
                PolymarketWsError::InvalidSnapshot(reason.into()),
                "after rejected tick-recovery snapshot",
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

            drop(integrity);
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
    if ctx.subscriptions.active_delta_subs.contains(&instrument_id) {
        // Only a usable snapshot may complete recovery: parse and apply
        // first, then record. Recording an unusable snapshot would let
        // every replay mint a fresh episode and resubscribe forever.
        // A successful apply stages the new baseline instead of
        // committing it: the local book must not move until the
        // tracker accepts, or a rejected snapshot would desynchronize
        // later diffs from the consumer.
        let staged = stage_book_snapshot(snap, ctx, instrument_id, meta, ts_init);
        publish_snapshot_deltas(
            ctx,
            instrument_id,
            staged,
            ts_event,
            verified,
            position,
            state,
        );
    }

    if ctx.subscriptions.active_quote_subs.contains(&instrument_id) {
        publish_snapshot_quote(snap, ctx, instrument_id, meta, ts_init);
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
        comparison_book(ctx, instrument_id).filter(|book| book.update_count > 0)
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

fn publish_snapshot_deltas(
    ctx: &WsMessageContext,
    instrument_id: InstrumentId,
    staged: Option<(Option<OrderBookDeltas>, OrderBook)>,
    ts_event: UnixNanos,
    verified: bool,
    position: Option<BookPosition>,
    mut state: Option<&mut BookIntegrity>,
) {
    let Some((emit, baseline)) = staged else {
        // An unusable snapshot leaves the book gated inside the current episode
        reject_book_snapshot(
            ctx,
            instrument_id,
            PolymarketWsError::InvalidSnapshot("Book snapshot could not be applied".to_string()),
            "after snapshot application failure",
        );
        return;
    };

    // An obsolete snapshot cannot seed the book or emit deltas while a send is in flight.
    // Quotes use an independent subscription and are handled by the caller.
    if !ctx.subscriptions.book_sync.record_snapshot_if_subscribed(
        &ctx.subscriptions.active_delta_subs,
        instrument_id,
        Instant::now(),
    ) {
        return;
    }

    ctx.subscriptions
        .order_books
        .insert(instrument_id, baseline);

    if let Some(state) = state.as_mut() {
        state.accept_snapshot(ts_event, verified, position);
    }

    if let Some(deltas) = emit {
        publish_book_deltas(&ctx.data_sender, deltas, state);
    }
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

fn handle_price_changes(quotes: &PolymarketQuotes, ctx: &WsMessageContext) {
    let ts_init = ctx.clock.get_time_ns();

    let ts_event = match parse_timestamp_ms(&quotes.timestamp) {
        Ok(ts) => ts,
        Err(e) => {
            log::error!("Failed to parse price change timestamp: {e}");
            return;
        }
    };

    let mut resolved = Vec::with_capacity(quotes.price_changes.len());
    let mut groups: Vec<Vec<&PolymarketQuote>> = Vec::new();
    let mut group_indices = AHashMap::with_capacity(quotes.price_changes.len());
    for change in &quotes.price_changes {
        let token_id = change.asset_id;

        let Some(meta) = lookup_token_meta(ctx, token_id) else {
            continue;
        };

        let group_index = *group_indices.entry(meta.instrument_id).or_insert_with(|| {
            let index = groups.len();
            groups.push(Vec::new());
            index
        });

        groups[group_index].push(change);
        resolved.push((group_index, meta, change));
    }

    for (group_index, meta, change) in resolved {
        let instrument_id = meta.instrument_id;
        if is_terminal_condition(ctx, instrument_id) {
            continue;
        }

        let changes = std::mem::take(&mut groups[group_index]);
        if !changes.is_empty() && ctx.subscriptions.active_delta_subs.contains(&instrument_id) {
            handle_book_changes(ctx, meta, changes, ts_event, ts_init);
        }

        if let Some(book) = comparison_book(ctx, instrument_id)
            && ts_event < book.ts_last
        {
            log::warn!(
                "Ignoring stale price change for {instrument_id}: ts_event={ts_event} < ts_last={}",
                book.ts_last,
            );
            continue;
        }

        publish_price_change_quote(change, ctx, instrument_id, ts_event, ts_init);
    }
}

fn publish_price_change_quote(
    change: &PolymarketQuote,
    ctx: &WsMessageContext,
    instrument_id: InstrumentId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) {
    if !ctx.subscriptions.active_quote_subs.contains(&instrument_id) {
        return;
    }

    let integrity = ctx.subscriptions.book_integrity.lock();
    if integrity.get(&instrument_id).is_some_and(|state| {
        state.quote_tick_mismatch(
            ts_event,
            change.best_bid.as_deref(),
            change.best_ask.as_deref(),
        )
    }) {
        return;
    }

    let Some(grid) = quote_grid(ctx, instrument_id) else {
        log::error!("No instrument for {instrument_id}");
        return;
    };

    // Clone and drop guard before emit to avoid DashMap deadlock
    let last_quote = ctx
        .subscriptions
        .last_quotes
        .get(&instrument_id)
        .map(|r| *r);

    match parse_quote_from_price_change(
        change,
        instrument_id,
        grid.price_precision,
        grid.size_precision,
        grid.price_increment,
        ctx.drop_quotes_missing_side,
        last_quote.as_ref(),
        ts_event,
        ts_init,
    ) {
        Ok(Some(quote)) => {
            emit_quote_if_changed(ctx, instrument_id, quote, true);
        }
        Ok(None) => {}
        Err(e) => {
            log::error!("Failed to parse quote from price change: {e}");
        }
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
    if update_state.is_stale_tick(&token_id, ts_event) {
        log::debug!(
            "Ignoring stale tick size change for {} at {}",
            change.asset_id,
            change.timestamp,
        );
        return;
    }

    let meta = ctx
        .subscriptions
        .token_meta
        .get(&token_id)
        .map(|meta| *meta);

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

fn handle_new_market(nm: PolymarketNewMarket, ctx: &WsMessageContext) {
    if !ctx.subscriptions.subscribe_new_markets {
        log::trace!("Ignoring new market event (subscribe_new_markets=false)");
        return;
    }

    if let Some(ref nf) = ctx.new_market_filter
        && !nf.accept_new_market(&nm)
    {
        log::debug!("New market slug={} rejected by new_market_filter", nm.slug);
        return;
    }

    let dedupe_key = new_market_dedupe_key(&nm);
    let fetch_condition_id = new_market_fetch_condition_id(&nm);
    let slug = nm.slug;

    if ctx
        .new_market_inflight_keys
        .insert(dedupe_key.clone(), ())
        .is_some()
    {
        log::debug!(
            "Deduped new market event key='{dedupe_key}' slug='{slug}' (fetch already in-flight)",
        );
        return;
    }

    let recovery = TickRecovery {
        clob: ctx.clob_client.clone(),
        ctx: ctx.resolve_context(),
        state: ctx.instrument_update_state.clone(),
        tasks: ctx.tasks.clone(),
        book_timeout: ctx.book_snapshot_timeout,
    };

    let gamma_client = ctx.gamma_client.clone();
    let filters = ctx.filters.clone();
    let inflight_keys = ctx.new_market_inflight_keys.clone();
    let fetch_semaphore = ctx.new_market_fetch_semaphore.clone();

    let action = if nm.active {
        MarketStatusAction::Trading
    } else {
        MarketStatusAction::PreOpen
    };

    let tasks = ctx.tasks.clone();

    let inflight_guard = NewMarketInflightGuard::new(inflight_keys, dedupe_key.clone());
    let future = async move {
        let _inflight_guard = inflight_guard;
        let cancellation = &recovery.ctx.cancellation_token;
        let _permit = tokio::select! {
            permit = fetch_semaphore.clone().acquire_owned() => {
                match permit {
                    Ok(permit) => permit,
                    Err(_) => {
                        log::debug!("New market fetch semaphore closed");
                        return;
                    }
                }
            }
            () = cancellation.cancelled() => {
                log::debug!("New market fetch for '{slug}' cancelled before acquire");
                return;
            }
        };

        let snapshot = Arc::clone(&recovery.ctx.instruments.load());

        let result = fetch_new_market_instruments(
            &gamma_client,
            cancellation,
            &dedupe_key,
            &slug,
            fetch_condition_id,
        )
        .await;

        match result {
            Ok(Some(new_instruments)) => {
                publish_new_market_instruments(
                    &recovery,
                    &snapshot,
                    new_instruments,
                    &filters,
                    action,
                );
            }
            Ok(None) => {}
            Err(e) => {
                log::warn!("Failed to fetch instruments for new market slug '{slug}': {e}");
            }
        }
    };

    spawn_task(&tasks, future);
}

async fn fetch_new_market_instruments(
    gamma_client: &PolymarketGammaHttpClient,
    cancellation: &CancellationToken,
    dedupe_key: &str,
    slug: &str,
    fetch_condition_id: Option<String>,
) -> anyhow::Result<Option<Vec<InstrumentAny>>> {
    if let Some(condition_id) = fetch_condition_id {
        let mut attempt = 0_usize;

        loop {
            let params = GetGammaMarketsParams {
                condition_ids: Some(vec![condition_id.clone()]),
                ..Default::default()
            };

            let fetch = gamma_client.request_instruments_by_params_with_transient(params);

            let attempt_result = tokio::select! {
                r = fetch => r,
                () = cancellation.cancelled() => {
                    log::debug!("New market fetch for '{slug}' cancelled during shutdown");
                    return Ok(None);
                }
            };

            match attempt_result {
                Ok((instruments, transient)) => {
                    if !instruments.is_empty() {
                        return Ok(Some(instruments));
                    }

                    let transient_hit = transient.iter().any(|cid| cid == &condition_id);

                    if attempt < NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS {
                        attempt += 1;

                        let reason = if transient_hit {
                            "transient hydration"
                        } else {
                            "empty result"
                        };

                        log::debug!(
                            "New market empty fetch retry {attempt}/{NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS} for key='{dedupe_key}' slug='{slug}' ({reason})",
                        );

                        tokio::select! {
                            () = tokio::time::sleep(NEW_MARKET_EMPTY_RECHECK_DELAY) => {}
                            () = cancellation.cancelled() => {
                                log::debug!("New market fetch for '{slug}' cancelled during retry delay");
                                return Ok(None);
                            }
                        }
                        continue;
                    }

                    log::warn!(
                        "New market fetch returned no instruments for key='{dedupe_key}' slug='{slug}' after {NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS} recheck attempt(s)",
                    );
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
    } else {
        log::warn!(
            "New market slug='{slug}' missing condition identifiers; falling back to slug query",
        );
        tokio::select! {
            r = gamma_client.request_instruments_by_slugs_with_retry(vec![slug.to_string()]) => r.map(Some),
            () = cancellation.cancelled() => {
                log::debug!("New market slug fallback fetch for '{slug}' cancelled during shutdown");
                Ok(None)
            }
        }
    }
}

fn publish_new_market_instruments(
    recovery: &TickRecovery,
    snapshot: &AHashMap<InstrumentId, InstrumentAny>,
    new_instruments: Vec<InstrumentAny>,
    filters: &[Arc<dyn InstrumentFilter>],
    action: MarketStatusAction,
) {
    let ctx = &recovery.ctx;
    let checks = recovery.observe_batch(snapshot, &new_instruments);
    for inst in new_instruments {
        if ctx.cancellation_token.is_cancelled() {
            log::debug!("New market processing cancelled during shutdown");
            return;
        }

        let instrument_id = inst.id();
        let fetched_closed = market_closed(&inst) == Some(true);

        let Ok(SelectedInstrument {
            update_state,
            instrument,
            replace,
        }) = select_current_instrument(
            &recovery.state,
            &ctx.instruments,
            snapshot,
            &inst,
            |instrument| filters.iter().all(|f| f.accept(instrument)),
            &ctx.cancellation_token,
        )
        else {
            log::debug!("New market instrument {instrument_id} not admitted");
            continue;
        };

        if is_instrument_expired_and_not_reported_open(&instrument, ctx.clock.get_time_ns()) {
            log::debug!(
                "Skipping expired new market instrument {} during cache update",
                instrument.id()
            );
            continue;
        }

        apply_live_instrument(
            &ctx.subscriptions.closed_condition_ids,
            &update_state,
            &ctx.instruments,
            &ctx.subscriptions.token_meta,
            replace,
            &instrument,
            |instrument| {
                if let Some(instrument) = instrument
                    && let Err(e) = ctx
                        .data_sender
                        .send(DataEvent::Data(instrument.clone().into()))
                {
                    log::error!("Failed to emit new market instrument {instrument_id}: {e}");
                }

                if fetched_closed {
                    return;
                }

                let ts_now = ctx.clock.get_time_ns();

                let status = InstrumentStatus::new(
                    instrument_id,
                    action,
                    ts_now,
                    ts_now,
                    None,
                    None,
                    None,
                    None,
                    None,
                );

                if let Err(e) = ctx
                    .data_sender
                    .send(DataEvent::Data(NautilusData::InstrumentStatus(status)))
                {
                    log::error!("Failed to emit instrument status for {instrument_id}: {e}");
                }
            },
        );
    }

    recovery.schedule(checks);
}

fn handle_best_bid_ask(bba: &PolymarketBestBidAsk, ctx: &WsMessageContext) {
    let token_id = bba.asset_id;

    let Some(meta) = lookup_token_meta(ctx, token_id) else {
        return;
    };

    let instrument_id = meta.instrument_id;
    if is_terminal_condition(ctx, instrument_id)
        || !ctx.subscriptions.active_quote_subs.contains(&instrument_id)
    {
        return;
    }

    let ts_init = ctx.clock.get_time_ns();

    let ts_event = match parse_timestamp_ms(&bba.timestamp) {
        Ok(ts) => ts,
        Err(e) => {
            log::error!("Failed to parse best bid/ask timestamp: {e}");
            return;
        }
    };

    let _publication = ctx.subscriptions.book_integrity.lock();
    let last_quote = ctx
        .subscriptions
        .last_quotes
        .get(&instrument_id)
        .map(|quote| *quote);

    let Some(grid) = quote_grid(ctx, instrument_id) else {
        log::error!("No instrument for {instrument_id}");
        return;
    };

    let last_tops = last_quote.map_or((None, None), |quote| {
        (
            Some((quote.bid_price, quote.bid_size)),
            Some((quote.ask_price, quote.ask_size)),
        )
    });

    let (bid_top, ask_top) = match comparison_book(ctx, instrument_id) {
        Some(book) if book.ts_last > ts_event => {
            log::trace!("Ignoring best bid/ask older than local book for {instrument_id}");
            return;
        }
        Some(book) if !ctx.subscriptions.book_sync.book_gated(instrument_id) => (
            book.best_bid_price().zip(book.best_bid_size()),
            book.best_ask_price().zip(book.best_ask_size()),
        ),
        _ => last_tops,
    };

    match parse_quote_from_best_bid_ask(
        bba,
        instrument_id,
        grid.price_precision,
        grid.size_precision,
        grid.price_increment,
        ctx.drop_quotes_missing_side,
        bid_top,
        ask_top,
        ts_event,
        ts_init,
    ) {
        Ok(Some(quote)) => emit_quote_if_changed(ctx, instrument_id, quote, false),
        Ok(None) => {}
        Err(e) => log::error!("Failed to parse quote from best bid/ask: {e}"),
    }
}

fn lookup_token_meta(ctx: &WsMessageContext, token_id: Ustr) -> Option<TokenMeta> {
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

fn handle_market_resolution(resolved: PolymarketMarketResolved, ctx: &WsMessageContext) {
    let Some((pending_guard, requires_gamma)) = claim_market_resolution(&resolved, ctx) else {
        return;
    };

    let condition_id = resolved.market.to_string();
    let winning_asset_id = resolved.winning_asset_id;
    let winning_outcome = resolved.winning_outcome;
    let gamma_client = ctx.gamma_client.clone();
    let resolve_ctx = ctx.resolve_context();
    let tasks = ctx.tasks.clone();
    let asset_ids = resolved.assets_ids;

    let future = async move {
        let _pending_guard = pending_guard;
        let mut evidence = None;

        if requires_gamma {
            let resolution = match verify_market_resolution(
                &gamma_client,
                &resolve_ctx.cancellation_token,
                &condition_id,
                &asset_ids,
                &winning_asset_id,
                &winning_outcome,
            )
            .await
            {
                Ok(resolution) => resolution,
                Err(e) => {
                    log::warn!("Failed to verify market resolution for {condition_id}: {e}");
                    return;
                }
            };

            evidence = Some(resolution);
        }

        let result = apply_condition_resolution_with_assets(
            &resolve_ctx,
            &condition_id,
            &winning_asset_id,
            &winning_outcome,
            &asset_ids,
            evidence
                .as_ref()
                .map_or(SUPPORTED_MARKET_VERSION, |resolved| {
                    resolved.market_version.as_str()
                }),
            evidence.as_ref(),
        )
        .await;

        if let ResolveApplyResult::Applied { emitted_closes } = result
            && emitted_closes > 0
        {
            log::debug!(
                "Applied market_resolved for condition_id={condition_id} winner={winning_asset_id} ({winning_outcome}) instrument_closes={emitted_closes}",
            );
        }
    };

    if let Err(e) = tasks.spawn(future) {
        log::debug!("Skipping Polymarket data task after shutdown began: {e}");
    }
}

async fn verify_market_resolution(
    gamma_client: &PolymarketGammaHttpClient,
    cancellation_token: &CancellationToken,
    condition_id: &str,
    asset_ids: &[String],
    winning_asset_id: &str,
    winning_outcome: &str,
) -> Result<StrictResolvedMarket, HttpError> {
    let condition_ids = [condition_id.to_string()];
    gamma_client
        .retry_manager()
        .invocation(
            "gamma_verify_resolution",
            || async {
                let lookup = request_resolution_markets(gamma_client, &condition_ids, false)
                    .await
                    .map_err(|e| {
                        e.downcast::<HttpError>()
                            .unwrap_or_else(|e| HttpError::transport(e.to_string()))
                    })?;

                lookup
                    .markets
                    .iter()
                    .find(|market| market.condition_id == condition_id)
                    .and_then(|market| {
                        validate_ws_resolution(
                            market,
                            condition_id,
                            asset_ids,
                            winning_asset_id,
                            winning_outcome,
                        )
                    })
                    .ok_or_else(|| {
                        HttpError::transport("Gamma resolution metadata is missing or not final")
                    })
            },
            HttpError::is_retryable,
            |e| HttpError::transport(e.to_string()),
        )
        .cancellation_token(cancellation_token)
        .execute()
        .await
}

fn claim_market_resolution(
    resolved: &PolymarketMarketResolved,
    ctx: &WsMessageContext,
) -> Option<(PendingResolutionGuard, bool)> {
    let condition_id = resolved.market.as_str();
    let distinct_assets: AHashSet<&str> = resolved.assets_ids.iter().map(String::as_str).collect();
    if validate_outcome_ids(&resolved.assets_ids).is_err()
        || resolved.winning_outcome.trim().is_empty()
        || resolved.winning_asset_id.is_empty()
        || !distinct_assets.contains(resolved.winning_asset_id.as_str())
    {
        log::warn!(
            "Ignoring invalid market_resolved for condition_id={condition_id}: winner={} assets={:?}",
            resolved.winning_asset_id,
            resolved.assets_ids,
        );
        return None;
    }

    let _guard = ctx.resolve_watch_apply_mutex.lock();

    let resolution_instrument_ids = {
        ctx.subscriptions
            .active_instrument_status_subs
            .iter()
            .chain(ctx.subscriptions.active_instrument_close_subs.iter())
            .map(|id| *id)
            .filter(|instrument_id| {
                extract_condition_id(instrument_id).is_ok_and(|candidate| candidate == condition_id)
            })
            .collect::<AHashSet<_>>()
    };

    if !ctx.resolve_poll_watchlist.read().contains_key(condition_id)
        && resolution_instrument_ids.is_empty()
    {
        return None;
    }

    let watch_entry = ctx.resolve_poll_watchlist.read().get(condition_id).cloned();
    if watch_entry.as_ref().is_some_and(|entry| {
        entry
            .tracked
            .values()
            .any(|tracked| !distinct_assets.contains(tracked.token_id.as_str()))
    }) {
        log::warn!(
            "Ignoring market_resolved for condition_id={condition_id}: payload assets conflict with known resolution owners"
        );
        return None;
    }

    let watch_matches_asset = watch_entry.as_ref().is_some_and(|entry| {
        entry
            .tracked
            .values()
            .any(|tracked| distinct_assets.contains(tracked.token_id.as_str()))
    });

    let loaded = ctx.instruments.load();
    let intent_matches_asset = resolution_instrument_ids.iter().any(|instrument_id| {
        let token_id = loaded
            .get(instrument_id)
            .map(|instrument| instrument.raw_symbol().as_str().to_string())
            .or_else(|| extract_token_id(instrument_id).ok());
        token_id.is_some_and(|token_id| distinct_assets.contains(token_id.as_str()))
    });

    let owners: AHashSet<_> = resolution_instrument_ids
        .iter()
        .copied()
        .chain(
            watch_entry
                .iter()
                .flat_map(|entry| entry.tracked.values().map(|tracked| tracked.instrument_id)),
        )
        .collect();

    let versions: Vec<_> = owners
        .iter()
        .filter_map(|id| {
            if let Some(instrument) = loaded.get(id) {
                Some(
                    instrument
                        .info()
                        .and_then(|info| info.get_str(MARKET_VERSION_KEY))
                        .unwrap_or("missing"),
                )
            } else {
                watch_entry.as_ref().and_then(|entry| {
                    entry
                        .tracked
                        .values()
                        .find(|tracked| tracked.instrument_id == *id)
                        .map(|tracked| tracked.market_version.as_str())
                })
            }
        })
        .collect();

    let requires_gamma = versions.is_empty()
        || versions
            .iter()
            .any(|version| *version != SUPPORTED_MARKET_VERSION);
    drop(loaded);

    if !watch_matches_asset && !intent_matches_asset {
        log::warn!(
            "Ignoring market_resolved for condition_id={condition_id}: payload assets do not match local resolution owners"
        );
        return None;
    }

    let pending_guard = PendingResolutionGuard::try_claim(
        ctx.pending_resolutions.clone(),
        condition_id.to_string(),
        &resolved.winning_asset_id,
        &resolved.winning_outcome,
        false,
    )?;

    Some((pending_guard, requires_gamma))
}

fn emit_quote_if_changed(
    ctx: &WsMessageContext,
    instrument_id: InstrumentId,
    quote: QuoteTick,
    cache_unchanged: bool,
) {
    let existing = ctx
        .subscriptions
        .last_quotes
        .get(&instrument_id)
        .map(|existing| *existing);

    if existing.is_some_and(|existing| existing.ts_event > quote.ts_event) {
        log::trace!("Ignoring stale quote for {instrument_id}");
        return;
    }

    // Compare prices and sizes only; timestamps always differ between messages
    let emit = !matches!(
        existing,
        Some(existing) if existing.bid_price == quote.bid_price
            && existing.ask_price == quote.ask_price
            && existing.bid_size == quote.bid_size
            && existing.ask_size == quote.ask_size
    );

    if emit || cache_unchanged {
        ctx.subscriptions.last_quotes.insert(instrument_id, quote);
    }

    if emit
        && let Err(e) = ctx
            .data_sender
            .send(DataEvent::Data(NautilusData::Quote(quote)))
    {
        log::error!("Failed to emit quote tick: {e}");
    }
}

fn handle_book_changes(
    ctx: &WsMessageContext,
    meta: TokenMeta,
    mut changes: Vec<&PolymarketQuote>,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) {
    let instrument_id = meta.instrument_id;
    let mut integrity = ctx.subscriptions.book_integrity.lock();
    if !ctx.subscriptions.active_delta_subs.contains(&instrument_id) {
        return;
    }

    let state = integrity.entry(instrument_id).or_default();
    state.discard_retired_changes(&mut changes);
    let recover = if state.uses_sequence() || changes.iter().any(|change| change.epoch.is_some()) {
        handle_sequenced_book_changes(ctx, meta, &mut changes, ts_event, ts_init, state)
    } else {
        let mut recover = false;
        for changes in changes.chunk_by(|left, right| left.hash == right.hash) {
            recover |= handle_legacy_book_changes(ctx, meta, changes, ts_event, ts_init, state);
        }

        recover
    };

    drop(integrity);

    if recover {
        start_book_recovery(ctx, instrument_id);
    }
}

fn handle_sequenced_book_changes(
    ctx: &WsMessageContext,
    meta: TokenMeta,
    changes: &mut Vec<&PolymarketQuote>,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    state: &mut BookIntegrity,
) -> bool {
    let instrument_id = meta.instrument_id;
    let subscriptions = &ctx.subscriptions;
    let now = Instant::now();
    let stale = state.is_stale(ts_event);

    let snapshot_covers =
        !state.sequence_recovering && state.is_covered_by_unsequenced_snapshot(ts_event);

    if snapshot_covers && can_drop_before_observing_publisher(meta, changes, state) {
        return false;
    }

    let selected = select_sequenced_changes(changes, state, true);

    if changes.is_empty() {
        return false;
    }

    let position = if state.sequence_recovering {
        None
    } else {
        match selected {
            Ok(None) if !subscriptions.book_sync.book_gated(instrument_id) => return false,
            Ok(_) if snapshot_covers && can_parse_book_levels(meta, changes) => return false,
            Ok(position) if !stale => position,
            _ => None,
        }
    };

    if let Some(position) = position {
        let outcome = subscriptions.book_sync.validate_incremental_if_subscribed(
            &subscriptions.active_delta_subs,
            instrument_id,
            now,
        );

        if outcome != BookSequenceOutcome::Accept {
            state.observe_sequence_loss(ts_event, changes);
            return outcome == BookSequenceOutcome::Recover;
        }

        match apply_book_changes(ctx, meta, changes, ts_event, ts_init, state, true) {
            Ok(Some(deltas)) => {
                state.position = Some(position);
                state.record_publication(ts_event);
                publish_book_deltas(&ctx.data_sender, deltas, Some(state));
                return false;
            }
            Ok(None) => {}
            Err(e) => {
                log::warn!("Failed to apply sequenced book changes for {instrument_id}: {e}");
                state.rearm_tick_check();
                subscriptions.order_books.remove(&instrument_id);
            }
        }
    }

    state.observe_sequence_loss(ts_event, changes);
    let outcome = subscriptions.book_sync.request_recovery_if_subscribed(
        &subscriptions.active_delta_subs,
        instrument_id,
        now,
    );

    if outcome == BookSequenceOutcome::Recover {
        log::warn!("Book sequence lost for {instrument_id}, requesting a fresh snapshot");
    }

    outcome == BookSequenceOutcome::Recover
}

fn can_drop_before_observing_publisher(
    meta: TokenMeta,
    changes: &[&PolymarketQuote],
    state: &mut BookIntegrity,
) -> bool {
    if state.has_publisher() {
        return false;
    }

    let mut preview = changes.to_vec();
    select_sequenced_changes(&mut preview, state, false).is_ok()
        && can_parse_book_levels(meta, &preview)
}

fn can_parse_book_levels(meta: TokenMeta, changes: &[&PolymarketQuote]) -> bool {
    changes.iter().all(|change| {
        parse_price(&change.price, meta.price_precision).is_ok()
            && parse_quantity(&change.size, meta.size_precision).is_ok()
    })
}

fn select_sequenced_changes(
    changes: &mut Vec<&PolymarketQuote>,
    state: &mut BookIntegrity,
    observe_epochs: bool,
) -> Result<Option<BookPosition>, ()> {
    let mut position = state.position;
    let mut gap = false;
    let mut publisher_changed = false;
    changes.retain(|change| {
        if state.is_retired_epoch(change.epoch) {
            return false;
        }

        if observe_epochs && let Some(epoch) = change.epoch {
            publisher_changed |= state.observe_epoch(epoch);
        }

        let Some((epoch, seq)) = change.epoch.zip(change.seq) else {
            gap = true;
            return true;
        };

        if let Some((previous_epoch, previous_seq)) = position {
            if epoch == previous_epoch && seq <= previous_seq {
                return false;
            }

            gap |= epoch != previous_epoch || seq > previous_seq.saturating_add(1);
        }

        position = Some((epoch, seq));
        true
    });

    if publisher_changed {
        state.discard_retired_changes(changes);
        return Err(());
    }

    if gap {
        Err(())
    } else {
        Ok(position.filter(|_| !changes.is_empty()))
    }
}

fn handle_legacy_book_changes(
    ctx: &WsMessageContext,
    meta: TokenMeta,
    changes: &[&PolymarketQuote],
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    state: &mut BookIntegrity,
) -> bool {
    let instrument_id = meta.instrument_id;

    if !state.observe(ts_event) {
        return false;
    }

    let outcome = ctx
        .subscriptions
        .book_sync
        .validate_incremental_if_subscribed(
            &ctx.subscriptions.active_delta_subs,
            instrument_id,
            Instant::now(),
        );

    if outcome != BookSequenceOutcome::Accept
        && let Some(change) = changes.last()
    {
        state.withhold(&change.hash);
    }

    match outcome {
        BookSequenceOutcome::Suppress => return false,
        BookSequenceOutcome::Recover => return true,
        BookSequenceOutcome::Accept => {}
    }

    let result = apply_book_changes(ctx, meta, changes, ts_event, ts_init, state, false);
    match result {
        Ok(Some(deltas)) => {
            state.record_publication(ts_event);
            publish_book_deltas(&ctx.data_sender, deltas, Some(state));
        }
        Ok(None) => {}
        Err(e) => {
            log::warn!("Failed to apply book changes for {instrument_id}: {e}");
            state.rearm_tick_check();
            ctx.subscriptions.order_books.remove(&instrument_id);
            let outcome = ctx.subscriptions.book_sync.request_recovery_if_subscribed(
                &ctx.subscriptions.active_delta_subs,
                instrument_id,
                Instant::now(),
            );
            return outcome == BookSequenceOutcome::Recover;
        }
    }

    false
}

fn publish_book_deltas(
    data_sender: &EventSender<DataEvent>,
    deltas: OrderBookDeltas,
    state: Option<&mut BookIntegrity>,
) {
    let ts_event = deltas.ts_event;
    match data_sender.send(DataEvent::Data(deltas.into())) {
        Ok(()) => {
            if let Some(state) = state {
                state.release_tick_check(ts_event);
            }
        }
        Err(e) => log::error!("Failed to emit book deltas: {e}"),
    }
}

fn apply_book_changes(
    ctx: &WsMessageContext,
    meta: TokenMeta,
    changes: &[&PolymarketQuote],
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    state: &BookIntegrity,
    sequenced: bool,
) -> anyhow::Result<Option<OrderBookDeltas>> {
    let instrument_id = meta.instrument_id;

    let Some(change) = changes.last() else {
        return Ok(None);
    };

    if sequenced {
        validate_sequenced_book_grid(ctx, instrument_id, changes)?;
    }

    let mut parsed = Vec::with_capacity(changes.len());

    let results = parse_book_deltas(
        changes,
        instrument_id,
        meta.price_precision,
        meta.size_precision,
        ts_event,
        ts_init,
    );
    let prices = results
        .iter()
        .zip(changes)
        .filter_map(|(result, change)| result.is_ok().then_some(change.price.as_str()));
    let off_grid = !sequenced && state.reseed_tick_mismatch(ts_event, prices);

    for result in results {
        match result {
            Ok(delta) => parsed.push(delta),
            Err(e) if sequenced || state.snapshot_verified() => return Err(e),
            Err(e) => log::error!("Failed to parse book delta for {instrument_id}: {e}"),
        }
    }

    if parsed.is_empty() || off_grid {
        return Ok(None);
    }

    let deltas = OrderBookDeltas::new(instrument_id, parsed);

    let Some(mut book) = ctx.subscriptions.order_books.get_mut(&instrument_id) else {
        anyhow::bail!("Accepted snapshot has no cached book");
    };

    if sequenced {
        book.apply_deltas(&deltas)?;

        if is_crossed(&book) {
            anyhow::bail!("Sequenced book changes leave a crossed book");
        }

        return Ok(Some(deltas));
    }

    let deltas = apply_price_change(
        &mut book,
        deltas,
        change,
        meta.price_precision,
        meta.size_precision,
    );
    Ok(Some(deltas))
}

fn validate_sequenced_book_grid(
    ctx: &WsMessageContext,
    instrument_id: InstrumentId,
    changes: &[&PolymarketQuote],
) -> anyhow::Result<()> {
    let Some(grid) = quote_grid(ctx, instrument_id) else {
        anyhow::bail!("No instrument for sequenced book changes");
    };

    if prices_off_grid(
        grid.price_increment.as_decimal(),
        changes.iter().map(|change| change.price.as_str()),
    ) {
        anyhow::bail!("Sequenced book changes do not match the current tick");
    }

    Ok(())
}

// Effective-delta paths compare against the local book only when that mode is enabled
struct QuoteGrid {
    price_precision: u8,
    size_precision: u8,
    price_increment: Price,
}

// Callers hold the book integrity lock, which a confirmed tick holds while it updates the cache
// and publishes the instrument. Reading every grid field from one definition keeps the quote
// bounds, precision and the published instrument in step.
fn quote_grid(ctx: &WsMessageContext, instrument_id: InstrumentId) -> Option<QuoteGrid> {
    let instruments = ctx.instruments.load();
    let instrument = instruments.get(&instrument_id)?;
    Some(QuoteGrid {
        price_precision: instrument.price_precision(),
        size_precision: instrument.size_precision(),
        price_increment: instrument.price_increment(),
    })
}

fn comparison_book(
    ctx: &WsMessageContext,
    instrument_id: InstrumentId,
) -> Option<Ref<'_, InstrumentId, OrderBook>> {
    if ctx.compute_effective_deltas {
        ctx.subscriptions.order_books.get(&instrument_id)
    } else {
        None
    }
}

// The change's best prices already reflect the completed match, so levels beyond them are gone
fn apply_price_change(
    book: &mut OrderBook,
    deltas: OrderBookDeltas,
    change: &PolymarketQuote,
    price_precision: u8,
    size_precision: u8,
) -> OrderBookDeltas {
    let instrument_id = deltas.instrument_id;
    if let Err(e) = book.apply_deltas(&deltas) {
        log::error!("Failed to apply book deltas for {instrument_id}: {e}");
        return deltas;
    }

    if !is_crossed(book) {
        return deltas;
    }

    let parse_top = |top: Option<&str>| {
        top.map(|price| parse_price(price, price_precision))
            .transpose()
    };

    let (best_bid, best_ask) = match (
        parse_top(change.best_bid.as_deref()),
        parse_top(change.best_ask.as_deref()),
    ) {
        (Ok(bid), Ok(ask)) => (bid, ask),
        (Err(e), _) | (_, Err(e)) => {
            log::warn!("Book for {instrument_id} crossed with an invalid venue top: {e}");
            return deltas;
        }
    };

    let mut stale = Vec::new();
    if let Some(best_bid) = best_bid {
        stale.extend(
            book.bids(None)
                .map(|level| level.price.value)
                .take_while(|price| *price > best_bid)
                .map(|price| (OrderSide::Buy, price)),
        );
    }

    if let Some(best_ask) = best_ask {
        stale.extend(
            book.asks(None)
                .map(|level| level.price.value)
                .take_while(|price| *price < best_ask)
                .map(|price| (OrderSide::Sell, price)),
        );
    }

    let OrderBookDeltas {
        deltas: mut batch,
        ts_event,
        ts_init,
        ..
    } = deltas;

    if let Some(last) = batch.last_mut() {
        last.flags &= !(RecordFlag::F_LAST as u8);
    }

    for (side, price) in stale {
        let order = BookOrder::new(side, price, Quantity::zero(size_precision), 0);
        book.delete(order, 0, 0, ts_event);
        batch.push(OrderBookDelta::new(
            instrument_id,
            BookAction::Delete,
            order,
            0,
            0,
            ts_event,
            ts_init,
        ));
    }

    if let Some(last) = batch.last_mut() {
        last.flags |= RecordFlag::F_LAST as u8;
    }

    if is_crossed(book) {
        log::warn!("Book for {instrument_id} remains crossed at the venue top");
    }

    OrderBookDeltas::new(instrument_id, batch)
}

fn is_crossed(book: &OrderBook) -> bool {
    matches!(
        (book.best_bid_price(), book.best_ask_price()),
        (Some(bid), Some(ask)) if bid > ask
    )
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, VecDeque},
        hint::black_box,
        iter::from_fn,
        net::SocketAddr,
        num::NonZeroUsize,
        ops::{Deref, DerefMut},
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc::{Receiver, SyncSender, sync_channel},
        },
        task::{Context, Wake, Waker},
        thread::spawn,
        time::{Duration, Duration as StdDuration},
    };

    use ahash::AHashMap;
    use axum::{
        Router,
        extract::{
            Path, RawQuery, State,
            ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade},
        },
        http::StatusCode,
        response::{IntoResponse, Json, Response},
        routing::get,
    };
    use criterion::{BatchSize, Criterion, Throughput};
    use futures_util::StreamExt;
    use indexmap::IndexMap;
    use jiff::{SignedDuration, Timestamp, tz::Offset};
    use nautilus_common::{
        clients::DataClient,
        live::{dst::time::Instant, runner::replace_data_event_sender},
        messages::{
            DataResponse,
            data::{
                RequestBookSnapshot, RequestCustomData, RequestInstrument, RequestInstruments,
                RequestTrades, SubscribeBookDeltas, SubscribeInstrumentClose,
                SubscribeInstrumentStatus, SubscribeQuotes, UnsubscribeInstrumentClose,
                UnsubscribeInstrumentStatus,
            },
        },
        testing::wait_until_async,
    };
    use nautilus_core::{DurationNanos, Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
    use nautilus_live::book::{conformance::BookStreamChecker, recovery::BookRecoveryOutcome};
    use nautilus_model::{
        data::{BookOrder, CustomData as ModelCustomData, DataType, OrderBookDelta},
        enums::{
            AggressorSide, BookAction, InstrumentCloseType, MarketStatusAction, OrderSide,
            PositionSide, RecordFlag,
        },
        events::{PositionEvent, PositionOpened},
        identifiers::{
            AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId, Symbol,
            TraderId,
        },
        instruments::stubs::binary_option,
        types::{Currency, Price, Quantity},
    };
    use nautilus_network::{retry::RetryConfig, websocket::TransportBackend};
    use nautilus_testkit::events::collect_data_events_until_response;
    use rstest::rstest;
    use serde_json::{Value, from_str, from_value, to_string, to_value};
    use tokio::spawn as spawn_async; // tokio-import-ok
    use ustr::Ustr;

    use super::{
        super::{
            PolymarketDataClient, SubscriptionKind,
            instruments::{apply_live_instrument, cache_instrument_unchecked},
        },
        *,
    };
    use crate::{
        common::{
            consts::{POLYMARKET_CLIENT_ID, POLYMARKET_VENUE},
            enums::PolymarketOrderSide,
        },
        config::PolymarketDataClientConfig,
        filters::{PredicateFilter, market_closed, set_market_closed},
        http::{
            clob::PolymarketClobPublicClient, data_api::PolymarketDataApiHttpClient,
            gamma::parse_markets_with_transient,
        },
        resolve::{
            PolymarketResolveRequestSummaryData, RESOLVE_REQUEST_TYPE_NAME, ResolveBatchErrorMode,
            apply_condition_resolution, fetch_and_apply_resolutions_by_condition_ids,
            pause_resolve_watch_entries, update_resolve_watchlist_from_position_event_serialized,
            upsert_data_resolve_watch_entry_from_instrument,
            upsert_resolve_watch_entry_from_instrument,
        },
        websocket::{
            handler::{CycleMarketOutcome, HandlerCommand},
            messages::{
                PolymarketBestBidAsk, PolymarketBookLevel, PolymarketBookSnapshot,
                PolymarketMarketResolved, PolymarketQuote, PolymarketQuotes,
                PolymarketTickSizeChange, PolymarketTrade,
            },
            pool::{PolymarketMarketConnectionPool, PolymarketMarketPoolHandle},
        },
    };

    fn is_resolve_response(event: &DataEvent) -> bool {
        matches!(event, DataEvent::Response(DataResponse::Data(_)))
    }

    type CacheProbe = Arc<dyn Fn() -> bool + Send + Sync>;

    struct TestWsContext {
        ctx: WsMessageContext,
        task_group: Option<TaskGroup>,
        _ws_rx:
            Option<tokio::sync::mpsc::UnboundedReceiver<crate::websocket::handler::HandlerCommand>>,
    }

    impl Deref for TestWsContext {
        type Target = WsMessageContext;

        fn deref(&self) -> &Self::Target {
            &self.ctx
        }
    }

    impl DerefMut for TestWsContext {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.ctx
        }
    }

    impl TestWsContext {
        async fn wait_for_tasks(&self) {
            wait_until_async(
                || async { self.task_group.as_ref().is_none_or(TaskGroup::all_finished) },
                StdDuration::from_secs(2),
            )
            .await;
        }
    }

    async fn record_json_ws_payloads(
        mut socket: WebSocket,
        received_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
    ) {
        while let Some(result) = socket.next().await {
            let Ok(message) = result else { break };
            match message {
                AxumWsMessage::Text(text) => {
                    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };

                    received_payloads.lock().await.push(payload);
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

    fn count_instrument_close_events(events: &[DataEvent]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentClose(_))))
            .count()
    }

    async fn collect_events_until<F>(
        data_rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        timeout: StdDuration,
        mut done: F,
    ) -> Vec<DataEvent>
    where
        F: FnMut(&[DataEvent]) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut events = Vec::new();

        loop {
            while let Ok(event) = data_rx.try_recv() {
                events.push(event);
            }

            if done(&events) || tokio::time::Instant::now() >= deadline {
                break;
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }

            let wait_for = remaining.min(StdDuration::from_millis(100));
            if let Ok(Some(event)) = tokio::time::timeout(wait_for, data_rx.recv()).await {
                events.push(event);
            }
        }

        events
    }

    fn stub_instrument(
        raw_symbol: &str,
        price_increment: Price,
        size_increment: Quantity,
    ) -> InstrumentAny {
        let mut binary = binary_option();
        binary.info = Some(Params::new(IndexMap::from([(
            "market_version".into(),
            serde_json::json!("v1"),
        )])));
        binary.id = InstrumentId::from(format!("{raw_symbol}.POLYMARKET").as_str());
        binary.raw_symbol = Symbol::new(raw_symbol);
        binary.currency = Currency::pUSD();
        binary.activation_ns = UnixNanos::default();
        binary.expiration_ns = UnixNanos::from(u64::MAX);
        binary.price_precision = price_increment.precision;
        binary.size_precision = size_increment.precision;
        binary.price_increment = price_increment;
        binary.size_increment = size_increment;
        InstrumentAny::BinaryOption(binary)
    }

    fn make_ws_ctx_with_gamma_base_url(
        gamma_base_url: &str,
    ) -> (
        TestWsContext,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) {
        let (data_tx, data_rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();

        let gamma_client = PolymarketGammaHttpClient::new(
            Some(gamma_base_url.to_string()),
            2,
            RetryConfig {
                max_retries: 0,
                initial_delay_ms: 1,
                max_delay_ms: 1,
                backoff_factor: 1.0,
                jitter_ms: 0,
                operation_timeout_ms: Some(2_000),
                immediate_first: true,
                max_elapsed_ms: Some(2_000),
            },
        )
        .expect("gamma client");

        let default_config = PolymarketDataClientConfig::default();
        let tasks = TaskGroup::new();
        let task_spawner = tasks.spawner().expect("open task group");
        let (ws_tx, ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let ws = crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(ws_tx, &[]);

        let instruments = Arc::new(AtomicMap::new());
        let watchlist = Arc::new(ResolveWatchlist::default());
        let owner_lock = Arc::new(Mutex::new(()));
        let deferred_resolutions = Arc::new(AtomicMap::new());

        let subscriptions = crate::data::DataSubscriptions::new(
            instruments.clone(),
            watchlist.clone(),
            deferred_resolutions.clone(),
            owner_lock.clone(),
            ws,
            false,
        );

        let ctx = WsMessageContext {
            clock: get_atomic_clock_realtime(),
            data_sender: data_tx.clone().into(),
            instruments,
            instrument_update_state: subscriptions.instrument_update_state.clone(),
            trade_id_suffixes: RefCell::default(),
            subscriptions,
            gamma_client,
            clob_client: PolymarketClobPublicClient::new(Some(gamma_base_url.to_owned()), 2)
                .unwrap(),
            filters: vec![],
            resolve_poll_watchlist: watchlist,
            resolve_watch_apply_mutex: owner_lock,
            pending_resolutions: Arc::new(DashMap::new()),
            deferred_resolutions,
            book_snapshot_timeout: Duration::from_secs(10),
            new_market_inflight_keys: Arc::new(DashMap::new()),
            new_market_fetch_semaphore: Arc::new(tokio::sync::Semaphore::new(
                default_config.new_market_fetch_max_concurrency,
            )),
            tasks: task_spawner.clone(),
            polybolt_feed: crate::polybolt::PolymarketPolyBoltFeed::new(
                "ws://localhost/polybolt".to_string(),
                TransportBackend::default(),
                get_atomic_clock_realtime(),
                data_tx.into(),
            ),
            new_market_filter: None,
            drop_quotes_missing_side: default_config.drop_quotes_missing_side,
            compute_effective_deltas: default_config.compute_effective_deltas,
            cancellation_token: task_spawner.cancellation_token(),
        };

        (
            TestWsContext {
                ctx,
                task_group: Some(tasks),
                _ws_rx: Some(ws_rx),
            },
            data_rx,
        )
    }

    fn make_ws_ctx() -> (
        TestWsContext,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) {
        make_ws_ctx_with_gamma_base_url("http://localhost")
    }

    fn seed_instrument(
        ctx: &WsMessageContext,
        raw_symbol: &str,
        price_increment: Price,
        size_increment: Quantity,
    ) -> InstrumentAny {
        let inst = stub_instrument(raw_symbol, price_increment, size_increment);
        cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &inst);
        inst
    }

    #[derive(Clone, Copy, Default)]
    struct SeedInstrumentContext<'a> {
        market_slug: Option<&'a str>,
        market_id: Option<&'a str>,
        condition_id: Option<&'a str>,
        min_order_size: Option<&'a str>,
        neg_risk: Option<bool>,
        expiration_ns: Option<UnixNanos>,
        market_closed: Option<bool>,
    }

    fn seed_instrument_with_context(
        ctx: &WsMessageContext,
        raw_symbol: &str,
        price_increment: Price,
        size_increment: Quantity,
        seed_ctx: SeedInstrumentContext<'_>,
    ) -> InstrumentAny {
        let mut inst = stub_instrument(raw_symbol, price_increment, size_increment);
        if let InstrumentAny::BinaryOption(ref mut binary) = inst {
            if let Some(expiration_ns) = seed_ctx.expiration_ns {
                binary.expiration_ns = expiration_ns;
            }

            let mut info = IndexMap::from([(
                "token_id".to_string(),
                serde_json::Value::String(raw_symbol.to_string()),
            )]);

            info.insert("market_version".into(), serde_json::json!("v1"));
            if let Some(market_slug) = seed_ctx.market_slug {
                info.insert(
                    "market_slug".to_string(),
                    serde_json::Value::String(market_slug.to_string()),
                );
            }

            if let Some(market_id) = seed_ctx.market_id {
                info.insert(
                    "market_id".to_string(),
                    serde_json::Value::String(market_id.to_string()),
                );
            }

            if let Some(condition_id) = seed_ctx.condition_id {
                info.insert(
                    "condition_id".to_string(),
                    serde_json::Value::String(condition_id.to_string()),
                );
            }

            if let Some(min_order_size) = seed_ctx.min_order_size {
                info.insert(
                    "min_order_size".to_string(),
                    serde_json::Value::String(min_order_size.to_string()),
                );
            }

            if let Some(neg_risk) = seed_ctx.neg_risk {
                info.insert("neg_risk".to_string(), neg_risk.into());
            }

            if let Some(closed) = seed_ctx.market_closed {
                info.insert("closed".to_string(), closed.into());
            }

            binary.info = Some(Params::new(info));
        }

        cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &inst);
        inst
    }

    fn stub_position_opened_event_with_position_id(
        instrument_id: InstrumentId,
        position_id: &str,
    ) -> PositionEvent {
        PositionEvent::PositionOpened(PositionOpened {
            trader_id: TraderId::from("TRADER-001"),
            strategy_id: StrategyId::from("STRATEGY-001"),
            instrument_id,
            position_id: PositionId::new(position_id),
            account_id: AccountId::from("ACCOUNT-001"),
            opening_order_id: ClientOrderId::from("ENTRY-1"),
            entry: OrderSide::Buy,
            side: PositionSide::Long,
            signed_qty: 1.into(),
            quantity: Quantity::from("1"),
            last_qty: Quantity::from("1"),
            last_px: Price::from("0.75"),
            currency: Currency::pUSD(),
            avg_px_open: "0.75".parse().unwrap(),
            realized_pnl: None,
            event_id: UUID4::new(),
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
        })
    }

    fn stub_position_opened_event(instrument_id: InstrumentId) -> PositionEvent {
        stub_position_opened_event_with_position_id(instrument_id, "P-1")
    }

    fn make_client_ws_ctx(client: &PolymarketDataClient) -> TestWsContext {
        let ctx = WsMessageContext {
            subscriptions: client.subscriptions.clone(),
            clock: client.clock,
            data_sender: client.data_sender.clone(),
            instruments: client.instruments.clone(),
            instrument_update_state: client.instrument_update_state.clone(),
            trade_id_suffixes: RefCell::default(),
            clob_client: client.clob_public_client.clone(),
            gamma_client: client.provider.http_client().clone(),
            filters: client.provider.filters(),
            resolve_poll_watchlist: client.resolve_poll_watchlist.clone(),
            resolve_watch_apply_mutex: client.resolve_watch_apply_mutex.clone(),
            pending_resolutions: client.pending_resolutions.clone(),
            deferred_resolutions: client.deferred_resolutions.clone(),
            book_snapshot_timeout: Duration::from_secs(client.config.book_snapshot_timeout_secs),
            new_market_inflight_keys: client.new_market_inflight_keys.clone(),
            new_market_fetch_semaphore: client.new_market_fetch_semaphore.clone(),
            tasks: client.tasks.spawner().expect("task spawner"),
            polybolt_feed: client.polybolt_feed.clone(),
            new_market_filter: client.config.new_market_filter.clone(),
            drop_quotes_missing_side: client.config.drop_quotes_missing_side,
            compute_effective_deltas: client.config.compute_effective_deltas,
            cancellation_token: client.cancellation_token.clone(),
        };

        TestWsContext {
            ctx,
            task_group: None,
            _ws_rx: None,
        }
    }

    fn make_new_market(slug: &str, active: bool) -> MarketWsMessage {
        make_new_market_with_ids(
            slug,
            &format!("cond-{slug}"),
            &format!("cond-{slug}"),
            active,
        )
    }

    fn make_new_market_with_condition(
        slug: &str,
        condition_id: &str,
        active: bool,
    ) -> MarketWsMessage {
        make_new_market_with_ids(slug, condition_id, condition_id, active)
    }

    fn make_new_market_with_ids(
        slug: &str,
        market: &str,
        condition_id: &str,
        active: bool,
    ) -> MarketWsMessage {
        MarketWsMessage::NewMarket(Box::new(PolymarketNewMarket {
            id: format!("id-{slug}"),
            question: format!("Will {slug} settle true?"),
            market: Ustr::from(market),
            slug: slug.to_string(),
            description: format!("desc-{slug}"),
            assets_ids: vec![format!("yes-{slug}"), format!("no-{slug}")],
            outcomes: vec!["Yes".to_string(), "No".to_string()],
            timestamp: "1700000003000".to_string(),
            tags: vec![],
            condition_id: condition_id.to_string(),
            active,
            clob_token_ids: vec![format!("yes-{slug}"), format!("no-{slug}")],
            order_price_min_tick_size: None,
            group_item_title: None,
            event_message: None,
            sports_market_type: None,
            line: None,
            game_start_time: None,
            taker_base_fee: None,
            fees_enabled: None,
            fee_schedule: None,
        }))
    }

    fn gamma_market_expired_fixture_value() -> Value {
        serde_json::from_str(include_str!("../../test_data/gamma_market.json"))
            .expect("gamma market fixture json")
    }

    fn gamma_market_future_closed_fixture_value() -> Value {
        let mut value = gamma_market_recheck_fixture_value();
        value["closed"] = Value::Bool(true);
        value
    }

    fn gamma_market_recheck_fixture_value() -> Value {
        let mut value = gamma_market_expired_fixture_value();
        let future_date = Offset::UTC
            .to_datetime(Timestamp::now() + SignedDuration::from_hours(24 * 365))
            .date();
        let end_date = format!("{}T00:00:00Z", future_date.strftime("%Y-%m-%d"));
        if let Some(root) = value.as_object_mut() {
            root.insert("endDate".to_string(), Value::String(end_date.clone()));
            root.insert(
                "endDateIso".to_string(),
                Value::String(end_date[..10].to_string()),
            );

            if let Some(events) = root.get_mut("events").and_then(Value::as_array_mut) {
                for event in events {
                    if let Some(event_obj) = event.as_object_mut() {
                        event_obj.insert("endDate".to_string(), Value::String(end_date.clone()));
                    }
                }
            }
        }

        value
    }

    fn gamma_market_fixture_for(
        condition_id: &str,
        yes_token_id: &str,
        no_token_id: &str,
        closed: bool,
    ) -> Value {
        let mut value = gamma_market_recheck_fixture_value();
        value["conditionId"] = Value::String(condition_id.to_string());
        value["clobTokenIds"] = Value::String(
            serde_json::to_string(&[yes_token_id, no_token_id]).expect("serialize token ids"),
        );
        value["closed"] = Value::Bool(closed);
        value
    }

    const TEST_CONDITION_ID: &str =
        "0x78443f961b9a65869dcb39359de9960165c7e5cbad0904eac7f29cd77872a63b";
    const TEST_TOKEN_ID_YES: &str =
        "104239898038807136052399800151408521467737075933964991162589336683346093173875";
    const TEST_TOKEN_ID_NO: &str =
        "71183960810705820955071415844881728181970340514894896943812046065452395013351";

    fn fixture_yes_instrument_id() -> InstrumentId {
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID_YES}.POLYMARKET").as_str())
    }

    fn fixture_no_instrument_id() -> InstrumentId {
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID_NO}.POLYMARKET").as_str())
    }

    fn fixture_instrument_id(condition_id: &str, token_id: &str) -> InstrumentId {
        InstrumentId::from(format!("{condition_id}-{token_id}.POLYMARKET").as_str())
    }

    fn instrument_from_gamma_fixture(value: Value) -> InstrumentAny {
        instruments_from_gamma_fixture(value)
            .into_iter()
            .next()
            .expect("fixture instrument")
    }

    fn instruments_from_gamma_fixture(value: Value) -> Vec<InstrumentAny> {
        let market = serde_json::from_value(value).expect("gamma market fixture");
        let definitions = crate::http::parse::parse_gamma_market(&market).expect("parse fixture");
        definitions
            .iter()
            .map(|definition| {
                crate::http::parse::create_instrument_from_def(definition, UnixNanos::default())
                    .expect("create fixture instrument")
            })
            .collect()
    }

    #[derive(Clone, Copy, Debug)]
    enum ExpiredPath {
        Quotes,
        BookSnapshot,
        Trades,
    }

    #[derive(Clone, Default)]
    struct NewMarketFetchTestServerState {
        total_requests: Arc<AtomicUsize>,
        inflight_requests: Arc<AtomicUsize>,
        max_inflight_requests: Arc<AtomicUsize>,
        seen_condition_ids: Arc<Mutex<Vec<Option<String>>>>,
        seen_slugs: Arc<Mutex<Vec<Option<String>>>>,
        empty_then_success_condition_id: Arc<Mutex<Option<String>>>,
        empty_then_success_payload: Arc<Mutex<Option<Value>>>,
        per_condition_requests: Arc<Mutex<AHashMap<String, usize>>>,
        response_delay_ms: u64,
    }

    fn query_param(raw_query: Option<String>, key: &str) -> Option<String> {
        let raw = raw_query?;
        raw.split('&').find_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let pair_key = parts.next().unwrap_or("");
            if pair_key != key {
                return None;
            }

            Some(parts.next().unwrap_or("").to_string())
        })
    }

    async fn handle_new_market_gamma_markets(
        RawQuery(raw_query): RawQuery,
        State(state): State<NewMarketFetchTestServerState>,
    ) -> Json<Value> {
        state.total_requests.fetch_add(1, Ordering::SeqCst);
        let inflight = state.inflight_requests.fetch_add(1, Ordering::SeqCst) + 1;
        let condition_id = query_param(raw_query.clone(), "condition_ids");
        let slug = query_param(raw_query, "slug");

        state.seen_condition_ids.lock().push(condition_id.clone());
        state.seen_slugs.lock().push(slug);
        loop {
            let prev = state.max_inflight_requests.load(Ordering::SeqCst);
            if inflight <= prev {
                break;
            }

            if state
                .max_inflight_requests
                .compare_exchange(prev, inflight, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                break;
            }
        }

        if state.response_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(state.response_delay_ms)).await;
        }

        let response = if let Some(ref cid) = condition_id {
            let next_count = {
                let mut counts = state.per_condition_requests.lock();
                let next = counts.get(cid).copied().unwrap_or(0) + 1;
                counts.insert(cid.clone(), next);
                next
            };

            let target_cid = state.empty_then_success_condition_id.lock().clone();
            if target_cid.as_deref() == Some(cid.as_str()) && next_count >= 2 {
                state
                    .empty_then_success_payload
                    .lock()
                    .clone()
                    .unwrap_or_else(|| serde_json::json!([]))
            } else {
                serde_json::json!([])
            }
        } else {
            serde_json::json!([])
        };

        state.inflight_requests.fetch_sub(1, Ordering::SeqCst);
        Json(response)
    }

    async fn handle_new_market_gamma_markets_keyset(
        raw_query: RawQuery,
        state: State<NewMarketFetchTestServerState>,
    ) -> Json<Value> {
        let Json(markets) = handle_new_market_gamma_markets(raw_query, state).await;
        Json(serde_json::json!({"markets": markets}))
    }

    async fn start_new_market_test_server(state: NewMarketFetchTestServerState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind failed");
        let addr = listener.local_addr().expect("local_addr");
        let router = Router::new()
            .route("/markets", get(handle_new_market_gamma_markets))
            .route(
                "/markets/keyset",
                get(handle_new_market_gamma_markets_keyset),
            )
            .with_state(state);

        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") });
        addr
    }

    #[rstest]
    #[case(Some("v3"))]
    #[case(None)]
    #[case(Some("unknown"))]
    #[tokio::test]
    async fn unsupported_market_is_terminal(
        #[case] version: Option<&str>,
        #[values(false, true)] auto_load: bool,
        #[values(false, true)] empty_ids: bool,
        #[values(false, true)] closed: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!(version);
        market["closed"] = closed.into();
        if empty_ids {
            market["clobTokenIds"] = "[]".into();
        }

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.subscriptions.subscribe_new_markets = true;
        let ctx = make_client_ws_ctx(&client);

        if auto_load {
            let instrument_id = fixture_yes_instrument_id();
            client.subscriptions.active_quote_subs.insert(instrument_id);
            client.queue_pending_load(instrument_id);
        } else {
            handle_market_message(
                make_new_market_with_condition("unsupported", TEST_CONDITION_ID, true),
                &ctx,
            );
        }

        wait_until_async(
            || async {
                !state.queries.lock().is_empty()
                    && !client.auto_load_scheduled.load(Ordering::Acquire)
                    && ctx.new_market_inflight_keys.is_empty()
                    && client.tasks.all_finished()
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(state.queries.lock().len(), 1);
        assert!(client.instruments.load().is_empty());
        assert!(client.subscriptions.token_meta.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[case(Some("v2"))]
    #[case(None)]
    #[case(Some("unknown"))]
    #[tokio::test]
    async fn unsupported_market_from_closed_probe_is_terminal(
        #[case] version: Option<&str>,
        #[values(false, true)] empty_ids: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!(version);
        market["closed"] = true.into();
        if empty_ids {
            market["clobTokenIds"] = "[]".into();
        }

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        let instrument_id = fixture_yes_instrument_id();
        client.subscriptions.active_quote_subs.insert(instrument_id);
        client.queue_pending_load(instrument_id);

        wait_until_async(
            || async {
                !state.queries.lock().is_empty()
                    && !client.auto_load_scheduled.load(Ordering::Acquire)
                    && client.tasks.all_finished()
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(state.queries.lock().len(), 2);
        assert!(client.instruments.load().is_empty());
        assert!(client.subscriptions.token_meta.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_condition_empty_then_success_recheck_loads_instrument() {
        let state = NewMarketFetchTestServerState::default();
        let target_condition = "0xcondition-recheck";
        *state.empty_then_success_condition_id.lock() = Some(target_condition.to_string());
        *state.empty_then_success_payload.lock() =
            Some(serde_json::json!([gamma_market_recheck_fixture_value()]));

        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, mut data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        handle_market_message(
            make_new_market_with_ids(
                "btc-updown-5m-recheck",
                target_condition,
                target_condition,
                true,
            ),
            &ctx,
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        loop {
            let done = state.total_requests.load(Ordering::SeqCst) >= 2
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && ctx.new_market_inflight_keys.is_empty()
                && !ctx.instruments.load().is_empty();

            if done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for empty-then-success recheck flow",
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let seen_condition_ids = state.seen_condition_ids.lock().clone();
        assert!(
            seen_condition_ids
                .iter()
                .all(|cid| cid.as_deref() == Some(target_condition)),
            "all requests should query target condition_id, saw: {seen_condition_ids:?}",
        );
        assert_eq!(
            state.total_requests.load(Ordering::SeqCst),
            2,
            "single recheck policy should perform exactly two condition fetch attempts",
        );

        let mut emitted_instrument = false;

        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(200), data_rx.recv()).await
        {
            if matches!(event, DataEvent::Data(NautilusData::Instrument(_))) {
                emitted_instrument = true;
                break;
            }
        }

        assert!(
            emitted_instrument,
            "expected emitted DataEvent::Data(NautilusData::Instrument(...)) after successful recheck"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_does_not_restore_terminal_condition_live_state() {
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let mut ctx = make_client_ws_ctx(&client);
        ctx.subscriptions.subscribe_new_markets = true;
        client
            .subscriptions
            .closed_condition_ids
            .lock()
            .insert(TEST_CONDITION_ID.to_string());

        handle_market_message(
            make_new_market_with_condition("terminal-condition", TEST_CONDITION_ID, true),
            &ctx,
        );

        wait_until_async(
            || {
                let state = state.clone();
                let ctx = &ctx;
                async move {
                    !state.queries.lock().is_empty() && ctx.new_market_inflight_keys.is_empty()
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(ctx.instruments.load().is_empty());
        assert!(ctx.subscriptions.token_meta.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[case::open(false, false, false, MarketStatusAction::Trading)]
    #[case::pre_open(false, false, false, MarketStatusAction::PreOpen)]
    #[case::terminal(true, false, false, MarketStatusAction::Trading)]
    #[case::filtered(false, true, false, MarketStatusAction::Trading)]
    #[case::fetched_closed(false, false, true, MarketStatusAction::Trading)]
    #[tokio::test]
    async fn new_market_emits_status_after_definition_is_superseded(
        #[case] terminal: bool,
        #[case] reject_current: bool,
        #[case] fetched_closed: bool,
        #[case] expected_action: MarketStatusAction,
    ) {
        let release = Arc::new(tokio::sync::Semaphore::new(0));

        let market = if fetched_closed {
            let mut market = gamma_market_expired_fixture_value();
            market["closed"] = true.into();
            market
        } else {
            gamma_market_recheck_fixture_value()
        };

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([market.clone()]),
                release.clone(),
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let mut ctx = make_client_ws_ctx(&client);
        ctx.subscriptions.subscribe_new_markets = true;
        let expiry = "2099-12-01T00:00:00Z".parse().unwrap();

        if reject_current {
            ctx.filters.push(Arc::new(PredicateFilter::new(
                "reject-corrected-expiry",
                move |instrument| instrument.expiration_ns() != Some(expiry),
            )));
        }

        handle_market_message(
            make_new_market_with_condition(
                "superseded-definition",
                TEST_CONDITION_ID,
                expected_action == MarketStatusAction::Trading,
            ),
            &ctx,
        );
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(3),
        )
        .await;

        let mut newer = market;
        newer["closed"] = false.into();
        newer["endDate"] = serde_json::json!("2099-12-01T00:00:00Z");
        let current =
            parse_markets_with_transient(&[from_value(newer).unwrap()], UnixNanos::from(25)).0;

        for instrument in &current {
            cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, instrument);
        }

        if terminal {
            ctx.subscriptions
                .closed_condition_ids
                .lock()
                .insert(TEST_CONDITION_ID.into());
        }

        release.add_permits(1);
        wait_until_async(
            || async { ctx.new_market_inflight_keys.is_empty() },
            StdDuration::from_secs(3),
        )
        .await;

        let mut delivered = AHashSet::new();

        while let Ok(event) = data_rx.try_recv() {
            let DataEvent::Data(NautilusData::InstrumentStatus(status)) = event else {
                panic!("expected only instrument status, was {event:?}");
            };

            assert_eq!(status.action, expected_action);
            assert!(delivered.insert(status.instrument_id));
        }

        let expected = if terminal || reject_current || fetched_closed {
            AHashSet::new()
        } else {
            current.iter().map(Instrument::id).collect()
        };

        assert_eq!(delivered, expected);

        for instrument in &current {
            assert_eq!(
                ctx.instruments.load()[&instrument.id()].expiration_ns(),
                instrument.expiration_ns()
            );
        }
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_past_end_honors_gamma_closure(#[values(false, true)] closed: bool) {
        let mut market = gamma_market_expired_fixture_value();
        market["closed"] = closed.into();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let mut ctx = make_client_ws_ctx(&client);
        ctx.subscriptions.subscribe_new_markets = true;

        handle_market_message(
            make_new_market_with_condition("past-end", TEST_CONDITION_ID, true),
            &ctx,
        );
        wait_until_async(
            || async {
                !state.queries.lock().is_empty() && ctx.new_market_inflight_keys.is_empty()
            },
            StdDuration::from_secs(3),
        )
        .await;

        let events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        let published = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::Instrument(instrument)) => Some(instrument),
                _ => None,
            })
            .collect::<Vec<_>>();

        let expected = if closed { 0 } else { 2 };

        assert_eq!(client.instruments.load().len(), expected);
        assert_eq!(client.subscriptions.token_meta.len(), expected);
        assert_eq!(published.len(), expected);

        for instrument in published {
            assert_eq!(crate::filters::market_closed(instrument), Some(false));
            assert_eq!(
                client.instruments.get_cloned(&instrument.id()),
                Some(instrument.as_ref().clone())
            );
        }
    }

    #[rstest]
    #[tokio::test]
    async fn instrument_requests_past_end_honor_gamma_closure(
        #[values(false, true)] multiple: bool,
        #[values(false, true)] closed: bool,
    ) {
        let mut market = gamma_market_expired_fixture_value();
        market["closed"] = closed.into();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let instrument_id = fixture_yes_instrument_id();
        let request_id = UUID4::new();

        if multiple {
            client
                .request_instruments(RequestInstruments::new(
                    None,
                    None,
                    Some(client.client_id),
                    None,
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
        } else {
            client
                .request_instrument(RequestInstrument::new(
                    instrument_id,
                    None,
                    None,
                    Some(client.client_id),
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
        }

        let events = nautilus_testkit::events::collect_data_events_until_response(
            &mut data_rx,
            request_id,
            StdDuration::from_secs(3),
        )
        .await;

        let response = events
            .iter()
            .find_map(|event| match event {
                DataEvent::Response(response) => Some(response),
                _ => None,
            })
            .expect("instrument response");

        let response_instruments = match response {
            DataResponse::Instruments(response) => {
                assert!(multiple);
                assert_eq!(response.correlation_id, request_id);
                assert_eq!(response.data.len(), 2);
                response.data.iter().collect::<Vec<_>>()
            }
            DataResponse::Instrument(response) => {
                assert!(!multiple);
                assert_eq!(response.correlation_id, request_id);
                assert_eq!(response.instrument_id, instrument_id);
                vec![&response.data]
            }
            other => panic!("expected instrument response, was {other:?}"),
        };

        let expected = if closed {
            0
        } else if multiple {
            2
        } else {
            1
        };

        let publish_count = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::Instrument(instrument)) => Some(instrument),
                _ => None,
            })
            .count();

        assert_eq!(client.instruments.load().len(), expected);
        assert_eq!(client.subscriptions.token_meta.len(), expected);
        assert_eq!(publish_count, expected);

        for instrument in response_instruments {
            assert_eq!(crate::filters::market_closed(instrument), Some(closed));
            assert!(crate::filters::is_expired(
                instrument,
                client.clock.get_time_ns()
            ));

            if !closed {
                assert_eq!(
                    client.instruments.get_cloned(&instrument.id()),
                    Some(instrument.clone())
                );
                let token = Ustr::from(instrument.raw_symbol().as_str());
                assert_eq!(
                    client
                        .subscriptions
                        .token_meta
                        .get(&token)
                        .unwrap()
                        .instrument_id,
                    instrument.id()
                );
            }
        }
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
    async fn instrument_requests_skip_terminal_and_retired_cache_updates(
        #[values(false, true)] multiple: bool,
        #[values(false, true)] retired: bool,
    ) {
        let market = gamma_market_recheck_fixture_value();
        let mut expected_market = serde_json::from_value(market.clone()).unwrap();
        crate::http::parse::enrich_market_fee_schedule(&mut expected_market);

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        if retired {
            client.instrument_update_state.lock().retire_generation();
        } else {
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .insert(TEST_CONDITION_ID.to_string());
        }

        let instrument_id = fixture_yes_instrument_id();
        let request_id = UUID4::new();

        if multiple {
            client
                .request_instruments(RequestInstruments::new(
                    None,
                    None,
                    Some(client.client_id),
                    None,
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
        } else {
            client
                .request_instrument(RequestInstrument::new(
                    instrument_id,
                    None,
                    None,
                    Some(client.client_id),
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
        }

        let events = nautilus_testkit::events::collect_data_events_until_response(
            &mut data_rx,
            request_id,
            StdDuration::from_secs(3),
        )
        .await;

        let response = events
            .iter()
            .find_map(|event| match event {
                DataEvent::Response(DataResponse::Instruments(response)) => {
                    assert!(multiple);
                    assert_eq!(response.correlation_id, request_id);
                    Some(response.data.iter().collect::<Vec<_>>())
                }
                DataEvent::Response(DataResponse::Instrument(response)) => {
                    assert!(!multiple);
                    assert_eq!(response.correlation_id, request_id);
                    assert_eq!(response.instrument_id, instrument_id);
                    Some(vec![&response.data])
                }
                _ => None,
            })
            .expect("instrument response");

        assert_eq!(response.len(), if multiple { 2 } else { 1 });

        let (mut expected, _) = crate::http::gamma::parse_markets_with_transient(
            &[expected_market],
            response[0].ts_init(),
        );

        if !multiple {
            expected.retain(|instrument| instrument.id() == instrument_id);
        }

        for instrument in &mut expected {
            if !retired && let InstrumentAny::BinaryOption(binary) = instrument {
                set_market_closed(binary, true);
            }
        }

        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::to_value(expected).unwrap()
        );

        assert!(
            events
                .iter()
                .all(|event| !matches!(event, DataEvent::Data(NautilusData::Instrument(_))))
        );
        assert!(client.instruments.load().is_empty());
        assert!(client.subscriptions.token_meta.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn instrument_request_returns_definition_updated_during_fetch() {
        let market = gamma_market_recheck_fixture_value();
        let instrument_id = fixture_yes_instrument_id();
        let release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([market.clone()]),
                release.clone(),
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let (initial, _) = parse_markets_with_transient(
            &[from_value(market.clone()).unwrap()],
            UnixNanos::default(),
        );
        let existing = initial
            .iter()
            .find(|instrument| instrument.id() == instrument_id)
            .unwrap();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            existing,
        );

        let request_id = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                instrument_id,
                None,
                None,
                Some(client.client_id),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(3),
        )
        .await;

        let mut refreshed_market = market;
        refreshed_market["endDate"] = serde_json::json!("2099-12-01T00:00:00Z");
        let (refreshed, _) = parse_markets_with_transient(
            &[from_value(refreshed_market).unwrap()],
            UnixNanos::from(25),
        );
        let refreshed = refreshed
            .iter()
            .find(|instrument| instrument.id() == instrument_id)
            .unwrap();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            refreshed,
        );
        release.add_permits(1);

        let events =
            collect_data_events_until_response(&mut data_rx, request_id, StdDuration::from_secs(3))
                .await;

        let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
            panic!("Expected instrument response");
        };

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(
            to_value(&response.data).unwrap(),
            to_value(refreshed).unwrap()
        );
        let cached = client.instruments.get_cloned(&instrument_id).unwrap();
        assert_eq!(cached.expiration_ns(), refreshed.expiration_ns());
    }

    const RECOVERY_BOOK_TIMESTAMP: &str = "1800000001000";

    async fn gamma_recovery_client(
        ticks: &[f64],
        clob: Router,
    ) -> (
        PolymarketDataClient,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) {
        let markets = ticks.iter().map(|tick| {
            let mut market = gamma_market_recheck_fixture_value();
            market["orderPriceMinTickSize"] = serde_json::json!(tick);
            market
        });

        gamma_recovery_market_client(markets, clob).await
    }

    async fn gamma_recovery_market_client(
        markets: impl IntoIterator<Item = Value>,
        clob: Router,
    ) -> (
        PolymarketDataClient,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) {
        let replies = markets
            .into_iter()
            .map(|market| ScriptedAutoLoadReply::ok(serde_json::json!([market])))
            .collect();
        let addr =
            start_scripted_auto_load_test_server(ScriptedAutoLoadServerState::new(replies, vec![]))
                .await;
        let (mut client, rx) = create_test_client(addr);
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            UnixNanos::from(1_800_000_000_000_000_000),
        )));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        client.clob_public_client =
            PolymarketClobPublicClient::new(Some(format!("http://{addr}")), 2).unwrap();

        tokio::spawn(async move { axum::serve(listener, clob).await.unwrap() });
        (client, rx)
    }

    async fn request_fixture_tick(
        client: &PolymarketDataClient,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) -> Price {
        let id = fixture_yes_instrument_id();
        let request_id = request_fixture_instrument(client, id);
        let events =
            collect_data_events_until_response(rx, request_id, StdDuration::from_secs(3)).await;

        let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
            panic!("expected instrument response");
        };

        let tick = response.data.price_increment();
        assert_eq!(client.instruments.load()[&id].price_increment(), tick);
        tick
    }

    fn request_fixture_instrument(client: &PolymarketDataClient, id: InstrumentId) -> UUID4 {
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
        request_id
    }

    #[rstest]
    #[tokio::test]
    async fn gamma_recovery_missing_tick_preserves_pending_proposal_and_current_metadata() {
        let router = Router::new().route(
            "/book",
            get(|| async {
                Json(serde_json::json!({"tick_size": "0.01", "timestamp": RECOVERY_BOOK_TIMESTAMP}))
            }),
        );

        let dates = ["2099-01-01T00:00:00Z", "2099-02-01T00:00:00Z"];

        let markets = [
            (Some(0.001), dates[0]),
            (Some(0.01), dates[0]),
            (None, dates[0]),
            (Some(0.01), dates[1]),
        ]
        .map(|(tick, expiry)| {
            let mut market = gamma_market_recheck_fixture_value();
            market["orderPriceMinTickSize"] = serde_json::json!(tick);
            market["endDate"] = serde_json::json!(expiry);
            market
        });

        let (client, mut rx) = gamma_recovery_market_client(markets, router).await;
        let id = fixture_yes_instrument_id();
        let fine = Price::from("0.001");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, fine);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, fine);

        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();
        assert_eq!(request_fixture_tick(&client, &mut rx).await, fine);

        let request_id = request_fixture_instrument(&client, id);
        let events =
            collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3))
                .await;

        let [
            DataEvent::Data(NautilusData::Instrument(refreshed)),
            DataEvent::Data(NautilusData::Instrument(recovered)),
            DataEvent::Response(DataResponse::Instrument(response)),
        ] = events.as_slice()
        else {
            panic!("expected metadata, recovered tick, and response");
        };

        let expiry = UnixNanos::from(4_073_587_200_000_000_000);
        assert_eq!(refreshed.expiration_ns(), Some(expiry));
        assert_eq!(refreshed.price_increment(), fine);
        assert_eq!(recovered.expiration_ns(), Some(expiry));
        assert_eq!(recovered.price_increment(), Price::from("0.01"));
        assert_eq!(recovered.ts_init(), client.clock.get_time_ns());
        assert!(response.data.same_definition(recovered));
    }

    #[rstest]
    #[tokio::test]
    async fn gamma_recovery_bulk_records_agreement_before_waiting_for_other_tokens() {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let release_yes = Arc::new(tokio::sync::Notify::new());
        let release_no = Arc::new(tokio::sync::Notify::new());

        let router = {
            let release_yes = release_yes.clone();
            let release_no = release_no.clone();
            Router::new().route(
                "/book",
                get(move |RawQuery(query): RawQuery| {
                    let token = query_param(query, "token_id").unwrap();
                    let yes = token == TEST_TOKEN_ID_YES;
                    let release = if yes {
                        release_yes.clone()
                    } else {
                        release_no.clone()
                    };

                    started_tx.send(token).unwrap();

                    async move {
                        release.notified().await;

                        let tick = if yes { "0.001" } else { "0.01" };
                        Json(serde_json::json!({"tick_size": tick, "timestamp": RECOVERY_BOOK_TIMESTAMP}))
                    }
                }),
            )
        };

        let (client, mut rx) =
            gamma_recovery_client(&[0.01, 0.001, 0.01, 0.001, 0.01, 0.001], router).await;
        let yes = fixture_yes_instrument_id();
        let no = fixture_no_instrument_id();
        for id in [yes, no, no, yes] {
            let request_id = request_fixture_instrument(&client, id);
            collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3))
                .await;
        }

        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();
        let no_request = request_fixture_instrument(&client, no);
        let started = tokio::time::timeout(StdDuration::from_secs(3), started_rx.recv())
            .await
            .unwrap();
        assert_eq!(started.as_deref(), Some(TEST_TOKEN_ID_NO));

        let bulk = UUID4::new();
        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(client.client_id),
                None,
                bulk,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        let events =
            collect_data_events_until_response(&mut rx, bulk, StdDuration::from_secs(3)).await;

        let Some(DataEvent::Response(DataResponse::Instruments(response))) = events.last() else {
            panic!("expected bulk response before CLOB reply");
        };

        assert_eq!(response.data.len(), 2);
        let started = tokio::time::timeout(StdDuration::from_secs(3), started_rx.recv())
            .await
            .unwrap();
        assert_eq!(started.as_deref(), Some(TEST_TOKEN_ID_YES));

        release_no.notify_one();
        let events =
            collect_data_events_until_response(&mut rx, no_request, StdDuration::from_secs(3))
                .await;

        let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
            panic!("expected instrument response");
        };

        assert_eq!(response.data.price_increment(), Price::from("0.001"));
        assert_eq!(
            client.instruments.load()[&no].price_increment(),
            Price::from("0.001")
        );
        assert_eq!(
            client.instruments.load()[&yes].price_increment(),
            Price::from("0.01")
        );
        release_yes.notify_one();
    }

    #[rstest]
    #[tokio::test]
    async fn gamma_recovery_retires_pending_disagreement() {
        let (client, mut rx) = gamma_recovery_client(&[0.01, 0.001], Router::new()).await;
        let id = fixture_yes_instrument_id();
        let token = Ustr::from(TEST_TOKEN_ID_YES);
        let coarse = Price::from("0.01");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert!(
            client
                .instrument_update_state
                .lock()
                .disagreements
                .contains_key(&token)
        );

        client.subscriptions.retire_instrument(id).await;

        assert!(
            !client
                .instrument_update_state
                .lock()
                .disagreements
                .contains_key(&token)
        );
        assert!(client.instruments.get_cloned(&id).is_none());
    }

    #[rstest]
    #[case::before_subscription(serde_json::json!("0.001"), true)]
    #[case::missed_after_previous_ws(serde_json::json!("0.01"), false)]
    #[case::malformed_clob_response(Value::Null, false)]
    #[tokio::test]
    async fn gamma_recovery_checks_persistent_disagreement(
        #[case] first_clob_tick: Value,
        #[case] confirmed: bool,
    ) {
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();

        let router = Router::new().route(
            "/book",
            get(move |RawQuery(query): RawQuery| {
                assert_eq!(
                    query_param(query, "token_id").as_deref(),
                    Some(TEST_TOKEN_ID_YES)
                );

                let tick = if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    first_clob_tick.clone()
                } else {
                    serde_json::json!("0.001")
                };

                async move { Json(serde_json::json!({"tick_size": tick, "timestamp": RECOVERY_BOOK_TIMESTAMP})) }
            }),
        );

        let (client, mut rx) =
            gamma_recovery_client(&[0.01, 0.001, 0.001, 0.001, 0.001, 0.001], router).await;
        let clock = client.clock;
        let coarse = Price::from("0.01");
        let fine = Price::from("0.001");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);

        if !confirmed {
            let mut ctx = make_client_ws_ctx(&client);
            ctx.compute_effective_deltas = true;
            handle_market_message(
                make_tick_change(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, "0.001", "0.01"),
                &ctx,
            );
            ctx.subscriptions
                .active_delta_subs
                .insert(fixture_yes_instrument_id());
            handle_market_message(
                make_snapshot(
                    TEST_CONDITION_ID,
                    TEST_TOKEN_ID_YES,
                    &[("0.50", "10"), ("0.54", "5"), ("0.56", "8"), ("0.59", "12")],
                ),
                &ctx,
            );
            assert!(
                ctx.subscriptions
                    .order_books
                    .contains_key(&fixture_yes_instrument_id())
            );
        }

        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        clock.increment_time(DurationNanos::from_secs(599)).unwrap();
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        clock.increment_time(DurationNanos::from_secs(2)).unwrap();

        let expected = if confirmed { fine } else { coarse };
        assert_eq!(request_fixture_tick(&client, &mut rx).await, expected);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        clock.increment_time(DurationNanos::from_secs(599)).unwrap();
        assert_eq!(request_fixture_tick(&client, &mut rx).await, expected);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        clock.increment_time(DurationNanos::from_secs(2)).unwrap();
        assert_eq!(request_fixture_tick(&client, &mut rx).await, fine);
        assert_eq!(hits.load(Ordering::SeqCst), if confirmed { 1 } else { 2 });

        if !confirmed {
            assert!(
                !client
                    .subscriptions
                    .order_books
                    .contains_key(&fixture_yes_instrument_id())
            );
            assert!(
                client
                    .subscriptions
                    .book_sync
                    .book_gated(fixture_yes_instrument_id())
            );
        }
    }

    #[rstest]
    #[case::instrument(false, "instrument request")]
    #[case::instruments(true, "instruments request")]
    #[tokio::test]
    async fn instrument_requests_fail_when_cancellation_prevents_tick_recovery(
        #[case] bulk: bool,
        #[case] description: &str,
    ) {
        let (mut client, mut rx) =
            gamma_recovery_client(&[0.01, 0.001, 0.001], Router::new()).await;
        let coarse = Price::from("0.01");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();

        client.cancellation_token.cancel();
        let instrument_id = fixture_yes_instrument_id();

        let request_id = if bulk {
            let request_id = UUID4::new();
            client
                .request_instruments(RequestInstruments::new(
                    None,
                    None,
                    Some(client.client_id),
                    None,
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
            request_id
        } else {
            request_fixture_instrument(&client, instrument_id)
        };

        let event = tokio::time::timeout(StdDuration::from_secs(3), rx.recv())
            .await
            .expect("instrument request must complete")
            .expect("data channel must remain open");

        let DataEvent::RequestFailed(failure) = event else {
            panic!("expected failed instrument request, was {event:?}");
        };

        client.disconnect().await.unwrap();

        assert_eq!(failure.request_id, request_id);
        assert_eq!(
            failure.reason,
            format!("Polymarket {description} cancelled")
        );
        assert!(failure.response.is_none());
        assert_eq!(
            client.instruments.load()[&instrument_id].price_increment(),
            coarse
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn instrument_request_fails_when_tick_recovery_is_cancelled() {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());

        let router = Router::new().route(
            "/book",
            get({
                let release = release.clone();
                move |RawQuery(query): RawQuery| {
                    started_tx.send(query_param(query, "token_id")).unwrap();
                    let release = release.clone();
                    async move {
                        release.notified().await;
                        Json(serde_json::json!({"tick_size": "0.001", "timestamp": RECOVERY_BOOK_TIMESTAMP}))
                    }
                }
            }),
        );

        let (mut client, mut rx) = gamma_recovery_client(&[0.01, 0.001, 0.001], router).await;
        let coarse = Price::from("0.01");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();

        let instrument_id = fixture_yes_instrument_id();
        let request_id = request_fixture_instrument(&client, instrument_id);
        let token = tokio::time::timeout(StdDuration::from_secs(3), started_rx.recv())
            .await
            .expect("tick lookup must start");
        assert_eq!(token.flatten().as_deref(), Some(TEST_TOKEN_ID_YES));

        // Isolate cancellation within recovery from the outer request task's cancellation
        client.cancellation_token.cancel();
        release.notify_one();

        let events = collect_events_until(&mut rx, StdDuration::from_secs(3), |events| {
            events
                .iter()
                .any(|event| matches!(event, DataEvent::RequestFailed(_) | DataEvent::Response(_)))
        })
        .await;

        client.disconnect().await.unwrap();

        let Some(DataEvent::RequestFailed(failure)) = events.last() else {
            panic!("expected failed instrument request");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, "Polymarket instrument request cancelled");
        assert!(failure.response.is_none());
        assert_eq!(
            client.instruments.load()[&instrument_id].price_increment(),
            coarse
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::active_book(true)]
    #[case::late_book(false)]
    #[tokio::test]
    async fn gamma_recovery_preserves_grid_across_buffered_ticks_and_reconnect(
        #[case] active_book: bool,
    ) {
        let router = Router::new().route(
            "/book",
            get(|| async {
                Json(
                    serde_json::json!({"tick_size": "0.001", "timestamp": RECOVERY_BOOK_TIMESTAMP}),
                )
            }),
        );

        let (client, mut rx) = gamma_recovery_client(&[0.01, 0.001, 0.001], router).await;
        let clock = client.clock;
        let id = fixture_yes_instrument_id();
        let mut ctx = make_client_ws_ctx(&client);
        ctx.compute_effective_deltas = true;
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.01")
        );

        let snapshot_at = |timestamp: UnixNanos| {
            let MarketWsMessage::Book(mut snapshot) = make_snapshot(
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                &[("0.50", "10"), ("0.54", "5"), ("0.56", "8"), ("0.59", "12")],
            ) else {
                panic!("expected snapshot");
            };

            snapshot.timestamp = (timestamp.as_u64() / 1_000_000).to_string();
            MarketWsMessage::Book(snapshot)
        };

        let buffered = snapshot_at(clock.get_time_ns());
        ctx.subscriptions.active_quote_subs.insert(id);
        if active_book {
            ctx.subscriptions.active_delta_subs.insert(id);
            handle_market_message(snapshot_at(clock.get_time_ns()), &ctx);
            assert!(ctx.subscriptions.order_books.contains_key(&id));
        }

        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.01")
        );

        // Own the recovery episode so the test controls when the replacement snapshot arrives
        let claim_recovery = || {
            ctx.subscriptions
                .book_sync
                .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, id)
                .expect("pre-claim recovery");
        };

        if active_book {
            claim_recovery();
        }

        clock.increment_time(DurationNanos::from_secs(601)).unwrap();
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.001")
        );
        assert!(!ctx.subscriptions.order_books.contains_key(&id));

        if active_book {
            assert!(ctx.subscriptions.book_sync.book_gated(id));
        } else {
            assert!(ctx.subscriptions.add_delta_subscription_intent(id, false));
            assert_eq!(
                ctx.subscriptions
                    .unsubscribe(id, SubscriptionKind::Deltas)
                    .as_deref(),
                Some(TEST_TOKEN_ID_YES),
            );
            assert!(ctx.subscriptions.add_delta_subscription_intent(id, false));
            claim_recovery();
        }

        handle_market_message(
            make_tick_change_at(
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                "0.001",
                "0.01",
                "1800000000500",
            ),
            &ctx,
        );
        assert_eq!(
            ctx.instruments.load()[&id].price_increment(),
            Price::from("0.001")
        );

        handle_ws_message(PolymarketWsMessage::Reconnected { shard_id: None }, &ctx);
        handle_market_message(buffered, &ctx);
        assert!(!ctx.subscriptions.order_books.contains_key(&id));
        assert!(ctx.subscriptions.book_sync.book_gated(id));

        if !active_book {
            dispatch_nex(
                &ctx,
                &serde_json::json!({
                    "event_type": "price_change",
                    "market": TEST_CONDITION_ID,
                    "timestamp": "1800000001600",
                    "price_changes": [nex_change(TEST_TOKEN_ID_YES, "0.50", "27", "BUY", 42)],
                }),
            );

            let MarketWsMessage::Book(mut before_confirmation) =
                snapshot_at(parse_timestamp_ms("1800000000999").unwrap())
            else {
                panic!("expected snapshot");
            };

            before_confirmation.tick_size = Some("0.001".to_string());
            handle_market_message(MarketWsMessage::Book(before_confirmation), &ctx);
            assert!(!ctx.subscriptions.order_books.contains_key(&id));
            assert!(ctx.subscriptions.book_sync.book_gated(id));
        }

        let venue_snapshot_time = parse_timestamp_ms("1800000001500").unwrap();

        let MarketWsMessage::Book(mut old_grid) = snapshot_at(venue_snapshot_time) else {
            panic!("expected snapshot");
        };

        old_grid.tick_size = Some("0.01".to_owned());
        handle_market_message(MarketWsMessage::Book(old_grid), &ctx);
        assert!(!ctx.subscriptions.order_books.contains_key(&id));
        assert!(ctx.subscriptions.book_sync.book_gated(id));

        assert!(venue_snapshot_time < clock.get_time_ns());
        handle_market_message(snapshot_at(venue_snapshot_time), &ctx);
        assert!(ctx.subscriptions.order_books.contains_key(&id));
        assert!(!ctx.subscriptions.book_sync.book_gated(id));

        handle_market_message(
            make_tick_change_at(
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                "0.001",
                "0.01",
                "1800000002000",
            ),
            &ctx,
        );
        assert_eq!(
            ctx.instruments.load()[&id].price_increment(),
            Price::from("0.01")
        );
        assert!(!ctx.subscriptions.order_books.contains_key(&id));
        assert!(ctx.subscriptions.book_sync.book_gated(id));
    }

    #[rstest]
    #[case::snapshot(true, None, false)]
    #[case::delta(false, None, false)]
    #[case::reconnect_off_grid(true, Some(RECOVERY_BOOK_TIMESTAMP), false)]
    #[case::reconnect_on_grid(false, Some(RECOVERY_BOOK_TIMESTAMP), false)]
    #[case::reconnect_newer_replay(true, Some("1800000001002"), false)]
    #[case::reconnect_after_newer_delta(true, Some("1800000001002"), true)]
    #[tokio::test]
    async fn gamma_recovery_rejects_off_grid_frame_at_reseed_timestamp(
        #[case] snapshot: bool,
        #[case] reconnect_replay: Option<&str>,
        #[case] newer_delta: bool,
    ) {
        let router = Router::new().route(
            "/book",
            get(|| async {
                Json(serde_json::json!({"tick_size": "0.01", "timestamp": RECOVERY_BOOK_TIMESTAMP}))
            }),
        );

        let (client, mut rx) = gamma_recovery_client(&[0.001, 0.01, 0.01], router).await;
        let id = fixture_yes_instrument_id();
        let mut ctx = make_client_ws_ctx(&client);
        ctx.compute_effective_deltas = true;
        ctx.book_snapshot_timeout = Duration::ZERO;
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.001")
        );
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.001")
        );
        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.01")
        );
        ctx.subscriptions.active_delta_subs.insert(id);

        let snapshot_at = |bid, timestamp: &str| {
            let MarketWsMessage::Book(mut book) = make_snapshot(
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                &[(bid, "10"), ("0.56", "8")],
            ) else {
                panic!("expected snapshot");
            };

            book.timestamp = timestamp.to_string();
            MarketWsMessage::Book(book)
        };

        let change_at = |price, timestamp: &str| {
            let MarketWsMessage::PriceChange(mut change) =
                make_price_change(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, price, "12")
            else {
                panic!("expected price change");
            };

            change.timestamp = timestamp.to_string();
            let level = &mut change.price_changes[0];
            if price == "0.995" {
                level.side = PolymarketOrderSide::Sell;
                level.best_bid = Some("0.50".to_string());
                level.best_ask = Some(price.to_string());
            } else {
                level.best_bid = Some(price.to_string());
                level.best_ask = Some("0.56".to_string());
            }

            MarketWsMessage::PriceChange(change)
        };

        handle_market_message(snapshot_at("0.50", RECOVERY_BOOK_TIMESTAMP), &ctx);
        let seeded = ctx.subscriptions.order_books.get(&id).unwrap().clone();
        assert_eq!(seeded.best_bid_price(), Some(Price::from("0.50")));
        assert!(!ctx.subscriptions.book_sync.book_gated(id));
        assert!(matches!(
            rx.try_recv(),
            Ok(DataEvent::Data(NautilusData::BookDeltas(_)))
        ));

        if let Some(replay_time) = reconnect_replay {
            let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
            ctx.subscriptions.ws_client =
                PolymarketMarketPoolHandle::test_single_shard(ws_tx, &[TEST_TOKEN_ID_YES]);
            handle_market_message(snapshot_at("0.50", "1800000001001"), &ctx);
            assert!(rx.try_recv().is_err());

            if newer_delta {
                handle_market_message(change_at("0.51", "1800000001001"), &ctx);
                assert!(matches!(
                    rx.try_recv(),
                    Ok(DataEvent::Data(NautilusData::BookDeltas(_)))
                ));
            }

            handle_ws_message(PolymarketWsMessage::Reconnected { shard_id: None }, &ctx);
            assert!(!ctx.subscriptions.order_books.contains_key(&id));

            let replay_bid = if snapshot { "0.505" } else { "0.50" };
            handle_market_message(snapshot_at(replay_bid, replay_time), &ctx);
            assert!(rx.try_recv().is_err());
            assert!(!ctx.subscriptions.order_books.contains_key(&id));
            assert!(ctx.subscriptions.book_sync.book_gated(id));
            let command = tokio::time::timeout(StdDuration::from_secs(3), ws_rx.recv())
                .await
                .expect("stale replay must request recovery without a snapshot timeout")
                .unwrap();

            let HandlerCommand::CycleMarketSubscription {
                asset_ids,
                gate,
                responder,
                ..
            } = command
            else {
                panic!("expected a replacement subscription");
            };

            assert_eq!(asset_ids, vec![TEST_TOKEN_ID_YES.to_string()]);
            gate.open();
            responder.send(CycleMarketOutcome::Completed).unwrap();
            handle_market_message(snapshot_at("0.50", "1800000001003"), &ctx);
            assert!(matches!(
                rx.try_recv(),
                Ok(DataEvent::Data(NautilusData::BookDeltas(_)))
            ));
            assert!(!ctx.subscriptions.book_sync.book_gated(id));
            return;
        }

        ctx.subscriptions.active_quote_subs.insert(id);

        let stale = if snapshot {
            snapshot_at("0.505", RECOVERY_BOOK_TIMESTAMP)
        } else {
            change_at("0.995", RECOVERY_BOOK_TIMESTAMP)
        };

        handle_market_message(stale, &ctx);
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&id)
                .unwrap()
                .best_bid_price(),
            Some(Price::from("0.50"))
        );
        assert!(!ctx.subscriptions.book_sync.book_gated(id));
        assert!(rx.try_recv().is_err());

        for (price, timestamp) in [("0.51", RECOVERY_BOOK_TIMESTAMP), ("0.52", "1800000001001")] {
            handle_market_message(change_at(price, timestamp), &ctx);
            assert_eq!(
                ctx.subscriptions
                    .order_books
                    .get(&id)
                    .unwrap()
                    .best_bid_price(),
                Some(Price::from(price))
            );
            assert!(matches!(
                rx.try_recv(),
                Ok(DataEvent::Data(NautilusData::BookDeltas(_)))
            ));

            let DataEvent::Data(NautilusData::Quote(quote)) = rx.try_recv().unwrap() else {
                panic!("expected quote on the recovered grid");
            };

            assert_eq!(quote.instrument_id, id);
            assert_eq!(quote.bid_price, Price::from(price));
            assert_eq!(quote.ask_price, Price::from("0.56"));
            assert_eq!(quote.bid_size, Quantity::from("12"));
            assert_eq!(quote.ask_size, Quantity::zero(6));
            assert_eq!(quote.ts_event, parse_timestamp_ms(timestamp).unwrap());
            assert_eq!(quote.ts_init, client.clock.get_time_ns());
        }
    }

    #[rstest]
    #[case::websocket_duplicate(true)]
    #[case::gamma_agreement(false)]
    #[tokio::test]
    async fn gamma_recovery_discards_invalidated_lookup(#[case] websocket: bool) {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let hits = Arc::new(AtomicUsize::new(0));

        let router = {
            let started = started.clone();
            let release = release.clone();
            let hits = hits.clone();
            Router::new().route(
                "/book",
                get(move || {
                    let release = release.clone();
                    let first = hits.fetch_add(1, Ordering::SeqCst) == 0;
                    started.notify_one();

                    async move {
                        if first {
                            release.notified().await;
                        }

                        Json(serde_json::json!({"tick_size": "0.001", "timestamp": RECOVERY_BOOK_TIMESTAMP}))
                    }
                }),
            )
        };

        let overlap_tick = if websocket { 0.001 } else { 0.01 };
        let (client, mut rx) =
            gamma_recovery_client(&[0.01, 0.001, 0.001, overlap_tick, 0.001, 0.001], router).await;
        let clock = client.clock;
        let coarse = Price::from("0.01");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        clock.increment_time(DurationNanos::from_secs(601)).unwrap();
        let request_id = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                fixture_yes_instrument_id(),
                None,
                None,
                Some(client.client_id),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();

        tokio::select! {
            () = started.notified() => {}
            _ = collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3)) => panic!("overdue request returned without checking the CLOB"),
        }
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        if websocket {
            let ctx = make_client_ws_ctx(&client);
            handle_market_message(
                make_tick_change(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, "0.01", "0.01"),
                &ctx,
            );
        }

        release.notify_one();
        let events =
            collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3))
                .await;

        let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
            panic!("expected instrument response")
        };

        assert_eq!(response.data.price_increment(), coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        clock.increment_time(DurationNanos::from_secs(601)).unwrap();
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.001")
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[rstest]
    #[tokio::test]
    async fn gamma_recovery_superseded_response_invalidates_lookup() {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let router = {
            let started = started.clone();
            let release = release.clone();
            Router::new().route(
                "/book",
                get(move || {
                    let release = release.clone();
                    started.notify_one();

                    async move {
                        release.notified().await;
                        Json(serde_json::json!({"tick_size": "0.001", "timestamp": RECOVERY_BOOK_TIMESTAMP}))
                    }
                }),
            )
        };

        let (client, mut rx) = gamma_recovery_client(&[0.01, 0.001, 0.001], router).await;
        let coarse = Price::from("0.01");
        let id = fixture_yes_instrument_id();
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();
        let request_id = request_fixture_instrument(&client, id);
        started.notified().await;

        // A response fetched before another refresh changed the metadata reports the cached tick
        let snapshot = client.instruments.load().as_ref().clone();
        let gamma = gamma_market_recheck_fixture_value();
        let mut refreshed = gamma.clone();
        refreshed["question"] = serde_json::json!("Refreshed question");
        let refreshed =
            parse_markets_with_transient(&[from_value(refreshed).unwrap()], UnixNanos::default()).0;
        super::super::instruments::cache_instruments_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &refreshed,
        );
        let overlapping =
            parse_markets_with_transient(&[from_value(gamma).unwrap()], UnixNanos::default()).0;
        let recovery = client.tick_recovery().unwrap();
        assert!(recovery.observe_batch(&snapshot, &overlapping).is_empty());

        release.notify_one();
        let events =
            collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3))
                .await;

        let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
            panic!("expected instrument response")
        };

        assert_eq!(response.data.price_increment(), coarse);
        assert_eq!(client.instruments.load()[&id].price_increment(), coarse);
    }

    #[rstest]
    #[tokio::test]
    async fn gamma_recovery_keeps_fresh_metadata_after_confirmation_publishes_first() {
        let router = Router::new().route(
            "/book",
            get(|| async {
                Json(
                    serde_json::json!({"tick_size": "0.001", "timestamp": RECOVERY_BOOK_TIMESTAMP}),
                )
            }),
        );

        let market = |tick: f64| {
            let mut market = gamma_market_recheck_fixture_value();
            market["orderPriceMinTickSize"] = serde_json::json!(tick);
            market
        };

        let mut refreshed = market(0.001);
        refreshed["question"] = serde_json::json!("Refreshed question");
        let gate = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([market(0.01)])),
                ScriptedAutoLoadReply::ok(serde_json::json!([market(0.001)])),
                ScriptedAutoLoadReply::gated(serde_json::json!([refreshed]), gate.clone()),
                ScriptedAutoLoadReply::ok(serde_json::json!([market(0.001)])),
            ],
            vec![],
        );

        let queries = state.queries.clone();
        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut rx) = create_test_client(addr);
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            UnixNanos::from(1_800_000_000_000_000_000),
        )));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let clob_addr = listener.local_addr().unwrap();
        client.clob_public_client =
            PolymarketClobPublicClient::new(Some(format!("http://{clob_addr}")), 2).unwrap();

        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let id = fixture_yes_instrument_id();
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.01")
        );
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.01")
        );
        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();

        // This fetch starts first but returns after the overdue check publishes
        let fresh_request = request_fixture_instrument(&client, id);

        while queries.lock().len() < 3 {
            tokio::task::yield_now().await;
        }

        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.001")
        );

        gate.add_permits(1);
        let events =
            collect_data_events_until_response(&mut rx, fresh_request, StdDuration::from_secs(3))
                .await;

        let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
            panic!("expected instrument response")
        };

        let cached = client.instruments.load()[&id].clone();
        assert_eq!(response.data.price_increment(), Price::from("0.001"));
        assert_eq!(cached.price_increment(), Price::from("0.001"));
        assert!(
            cached.info().unwrap()["gamma_market"]
                .as_str()
                .unwrap()
                .contains("Refreshed question")
        );
    }

    #[rstest]
    #[case::filter_for_gamma_tick("0.001", false)]
    #[case::filter_for_cached_tick("0.01", true)]
    #[tokio::test]
    async fn gamma_recovery_bulk_predicate_matches_returned_tick(
        #[case] tick: &str,
        #[case] yes: bool,
    ) {
        let (mut client, mut rx) = gamma_recovery_client(&[0.01, 0.001], Router::new()).await;
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.01")
        );
        client.add_instrument_filter(Arc::new(crate::filters::TagFilter::from_tag_id(84)));
        let wanted = Price::from(tick);
        client.add_instrument_filter(Arc::new(PredicateFilter::new(
            "price increment",
            move |inst| inst.price_increment() == wanted,
        )));
        let request_id = UUID4::new();
        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(client.client_id),
                None,
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        let events =
            collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3))
                .await;

        let Some(DataEvent::Response(DataResponse::Instruments(response))) = events.last() else {
            panic!("expected instruments response");
        };

        assert_eq!(response.data.len(), 1);
        let returned = &response.data[0];
        assert_eq!(
            returned.id(),
            if yes {
                fixture_yes_instrument_id()
            } else {
                fixture_no_instrument_id()
            }
        );
        assert_eq!(returned.price_increment(), wanted);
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
    async fn instrument_request_composes_live_tick_into_event_and_response() {
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let instrument_id = fixture_yes_instrument_id();
        client.instrument_update_state.lock().record_live_tick(
            Ustr::from(TEST_TOKEN_ID_YES),
            "0.005".parse().expect("tick size"),
            UnixNanos::from(1_700_000_001_000_000_000),
        );

        client
            .request_instrument(RequestInstrument::new(
                instrument_id,
                None,
                None,
                Some(client.client_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .expect("instrument request should start");

        let events = tokio::time::timeout(StdDuration::from_secs(3), async {
            let mut events = Vec::new();

            loop {
                let event = data_rx.recv().await.expect("data event channel closed");
                let is_response = matches!(event, DataEvent::Response(DataResponse::Instrument(_)));
                events.push(event);
                if is_response {
                    return events;
                }
            }
        })
        .await
        .expect("timed out waiting for instrument response");

        let published = events.iter().find_map(|event| match event {
            DataEvent::Data(NautilusData::Instrument(instrument)) => Some(instrument.as_ref()),
            _ => None,
        });

        let response = events.iter().find_map(|event| match event {
            DataEvent::Response(DataResponse::Instrument(response)) => Some(&response.data),
            _ => None,
        });

        for instrument in [published, response] {
            let instrument = instrument.expect("composed instrument");
            assert_eq!(instrument.price_precision(), 4);
            assert_eq!(instrument.price_increment(), Price::from("0.005"));
            assert_eq!(instrument.price_increment().precision, 4);
        }
    }

    #[rstest]
    #[tokio::test]
    async fn instrument_request_completes_when_live_tick_is_invalid() {
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.instrument_update_state.lock().record_live_tick(
            Ustr::from(TEST_TOKEN_ID_YES),
            "-0.01".parse().expect("tick size"),
            UnixNanos::from(1_700_000_001_000_000_000),
        );

        let instrument_id = fixture_yes_instrument_id();
        let request_id = request_fixture_instrument(&client, instrument_id);
        let event = tokio::time::timeout(StdDuration::from_secs(3), data_rx.recv())
            .await
            .expect("instrument request must complete")
            .expect("data channel must remain open");

        let DataEvent::RequestFailed(failure) = event else {
            panic!("expected request failure, was {event:?}");
        };

        client.disconnect().await.unwrap();

        assert_eq!(failure.request_id, request_id);
        assert_eq!(
            failure.reason,
            format!(
                "failed to apply live tick to instrument {instrument_id}: Tick size -0.01 must be positive"
            )
        );
        assert!(failure.response.is_none());
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn instruments_request_composes_live_tick_into_response_and_cache() {
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let instrument_id = fixture_yes_instrument_id();
        client.instrument_update_state.lock().record_live_tick(
            Ustr::from(TEST_TOKEN_ID_YES),
            "0.005".parse().expect("tick size"),
            UnixNanos::from(1_700_000_001_000_000_000),
        );

        let request_id = UUID4::new();
        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(client.client_id),
                None,
                request_id,
                UnixNanos::default(),
                None,
            ))
            .expect("instruments request should start");

        let response = tokio::time::timeout(StdDuration::from_secs(3), async {
            loop {
                match data_rx.recv().await.expect("data event channel closed") {
                    DataEvent::Response(DataResponse::Instruments(response))
                        if response.correlation_id == request_id =>
                    {
                        return response;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for instruments response");

        let response_instrument = response
            .data
            .iter()
            .find(|instrument| instrument.id() == instrument_id)
            .expect("Yes instrument in response");
        let cached_instrument = client
            .instruments
            .get_cloned(&instrument_id)
            .expect("Yes instrument in cache");

        for instrument in [response_instrument, &cached_instrument] {
            assert_eq!(instrument.price_precision(), 4);
            assert_eq!(instrument.price_increment(), Price::from("0.005"));
            assert_eq!(instrument.price_increment().precision, 4);
        }
    }

    #[rstest]
    #[tokio::test]
    async fn instruments_request_skips_invalid_live_tick_and_responds() {
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        client.instrument_update_state.lock().record_live_tick(
            Ustr::from(TEST_TOKEN_ID_YES),
            "-0.01".parse().expect("tick size"),
            UnixNanos::from(1_700_000_001_000_000_000),
        );

        let request_id = UUID4::new();
        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(client.client_id),
                None,
                request_id,
                UnixNanos::default(),
                None,
            ))
            .expect("instruments request should start");

        let response = tokio::time::timeout(StdDuration::from_secs(3), async {
            loop {
                match data_rx.recv().await.expect("data event channel closed") {
                    DataEvent::Response(DataResponse::Instruments(response))
                        if response.correlation_id == request_id =>
                    {
                        return response;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for instruments response");

        assert_eq!(response.data.len(), 1);
        assert_eq!(response.data[0].id(), fixture_no_instrument_id());
        assert!(
            !client
                .instruments
                .load()
                .contains_key(&fixture_yes_instrument_id())
        );
        assert!(
            client
                .instruments
                .load()
                .contains_key(&fixture_no_instrument_id())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_canceled_registration_cleans_inflight_key() {
        let (mut ctx, _data_rx) = make_ws_ctx();
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.task_group
            .as_ref()
            .expect("owned task group")
            .begin_shutdown();

        handle_market_message(make_new_market("btc-updown-5m-1", true), &ctx);

        assert!(
            ctx.task_group
                .as_ref()
                .expect("owned task group")
                .is_empty()
        );
        assert!(ctx.new_market_inflight_keys.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_dedupes_same_slug_and_cleans_inflight_on_cancel() {
        let state = NewMarketFetchTestServerState::default();
        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(0));

        handle_market_message(make_new_market("btc-updown-5m-1", true), &ctx);
        handle_market_message(make_new_market("btc-updown-5m-1", true), &ctx);

        assert_eq!(state.total_requests.load(Ordering::SeqCst), 0);
        assert_eq!(ctx.new_market_inflight_keys.len(), 1);
        assert!(
            ctx.new_market_inflight_keys
                .contains_key("cond:cond-btc-updown-5m-1")
        );
        assert_eq!(ctx.task_group.as_ref().expect("owned task group").len(), 1);

        let task_group = ctx.task_group.as_ref().expect("owned task group");
        task_group.begin_shutdown();
        task_group
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(1))
            .await
            .expect("new market fetch shutdown");

        assert!(task_group.is_empty());
        assert!(ctx.new_market_inflight_keys.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_fetches_respect_global_concurrency_cap() {
        let state = NewMarketFetchTestServerState {
            response_delay_ms: 150,
            ..NewMarketFetchTestServerState::default()
        };

        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        let slug_count = 6_usize;
        for idx in 0..slug_count {
            let slug = format!("asset-{idx}-updown-5m-1");
            handle_market_message(make_new_market(&slug, true), &ctx);
        }

        let expected_requests = slug_count * (1 + NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);

        loop {
            let done = state.total_requests.load(Ordering::SeqCst) >= expected_requests
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && ctx.new_market_inflight_keys.is_empty();

            if done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for new market fetch tasks to complete"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(
            state.total_requests.load(Ordering::SeqCst),
            expected_requests,
        );
        assert_eq!(state.max_inflight_requests.load(Ordering::SeqCst), 1);
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_same_slug_can_refetch_after_previous_completion() {
        let state = NewMarketFetchTestServerState {
            response_delay_ms: 50,
            ..NewMarketFetchTestServerState::default()
        };

        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        let slug = "btc-updown-5m-2";
        let dedupe_key = "cond:cond-btc-updown-5m-2";
        handle_market_message(make_new_market(slug, true), &ctx);

        let per_fetch_requests = 1 + NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS;
        let deadline_first = tokio::time::Instant::now() + Duration::from_secs(3);

        loop {
            let first_done = state.total_requests.load(Ordering::SeqCst) >= per_fetch_requests
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && !ctx.new_market_inflight_keys.contains_key(dedupe_key);

            if first_done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline_first,
                "timed out waiting for first slug fetch to complete"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        handle_market_message(make_new_market(slug, true), &ctx);

        let deadline_second = tokio::time::Instant::now() + Duration::from_secs(3);

        loop {
            let second_done = state.total_requests.load(Ordering::SeqCst) >= per_fetch_requests * 2
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && !ctx.new_market_inflight_keys.contains_key(dedupe_key);

            if second_done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline_second,
                "timed out waiting for second slug fetch to complete"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(
            state.total_requests.load(Ordering::SeqCst),
            per_fetch_requests * 2,
        );
    }

    #[rstest]
    #[case::condition_id(TEST_CONDITION_ID, Some(TEST_CONDITION_ID))]
    #[case::slug("", None)]
    #[tokio::test]
    async fn new_market_cancellation_during_fetch_cleans_inflight_slug(
        #[case] condition_id: &str,
        #[case] expected_condition_id: Option<&str>,
    ) {
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([market]),
                release,
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.gamma_client = gated_gamma_client(addr);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        handle_market_message(
            make_new_market_with_condition("eth-updown-5m-cancel", condition_id, true),
            &ctx,
        );
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(5),
        )
        .await;

        assert_eq!(ctx.new_market_inflight_keys.len(), 1);
        assert_eq!(ctx.new_market_fetch_semaphore.available_permits(), 0);

        ctx.cancellation_token.cancel();
        wait_until_async(
            || async {
                ctx.task_group
                    .as_ref()
                    .expect("owned task group")
                    .all_finished()
            },
            StdDuration::from_secs(5),
        )
        .await;

        let queries = state.queries.lock();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].condition_ids.as_deref(), expected_condition_id);
        assert!(ctx.new_market_inflight_keys.is_empty());
        assert_eq!(ctx.new_market_fetch_semaphore.available_permits(), 1);
        assert!(ctx.instruments.is_empty());
        assert!(data_rx.try_recv().is_err());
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
    #[tokio::test]
    async fn new_market_dedupes_mixed_slugs_when_condition_id_matches() {
        let state = NewMarketFetchTestServerState::default();
        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(0));

        let condition_id = "0xabc123";
        handle_market_message(
            make_new_market_with_condition("btc-updown-5m-window-a", condition_id, true),
            &ctx,
        );
        handle_market_message(
            make_new_market_with_condition("btc-updown-5m-window-b", condition_id, true),
            &ctx,
        );

        assert_eq!(state.total_requests.load(Ordering::SeqCst), 0);
        assert_eq!(ctx.new_market_inflight_keys.len(), 1);
        assert!(
            ctx.new_market_inflight_keys.contains_key("cond:0xabc123"),
            "mixed slug events with same condition_id should dedupe to one in-flight fetch",
        );
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_fetch_prefers_condition_id_query_over_slug_query() {
        let state = NewMarketFetchTestServerState::default();
        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        handle_market_message(
            make_new_market_with_ids(
                "btc-updown-5m-query-check",
                "0xmarket-condition-query",
                "0xcondition-query",
                true,
            ),
            &ctx,
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);

        loop {
            let done = state.total_requests.load(Ordering::SeqCst) >= 1
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && ctx.new_market_inflight_keys.is_empty();

            if done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for condition_id query fetch to complete"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let condition_ids = state.seen_condition_ids.lock();
        let slugs = state.seen_slugs.lock();
        assert_eq!(
            condition_ids.len(),
            1 + NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS,
        );
        assert_eq!(slugs.len(), 1 + NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS);
        assert!(
            condition_ids
                .iter()
                .all(|cid| cid.as_deref() == Some("0xcondition-query")),
        );
        assert_eq!(
            slugs.iter().filter(|slug| slug.is_none()).count(),
            1 + NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS,
            "condition-aware path should not send slug query for new_market fetch"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_fetch_falls_back_to_slug_when_identifiers_missing() {
        let state = NewMarketFetchTestServerState::default();
        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        handle_market_message(
            make_new_market_with_ids("btc-updown-5m-slug-fallback", "", "", true),
            &ctx,
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);

        loop {
            let done = state.total_requests.load(Ordering::SeqCst) >= 1
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && ctx.new_market_inflight_keys.is_empty();

            if done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for slug fallback fetch to complete"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let condition_ids = state.seen_condition_ids.lock();
        let slugs = state.seen_slugs.lock();
        assert_eq!(condition_ids.len(), 1);
        assert_eq!(slugs.len(), 1);
        assert_eq!(condition_ids[0], None);
        assert_eq!(slugs[0].as_deref(), Some("btc-updown-5m-slug-fallback"));
    }

    #[rstest]
    fn new_market_dedupe_key_prefers_condition_then_market_then_slug() {
        let MarketWsMessage::NewMarket(mut nm) =
            make_new_market_with_condition("btc-updown-5m-window-a", "0xcond123", true)
        else {
            panic!("expected new_market message");
        };

        assert_eq!(new_market_dedupe_key(&nm), "cond:0xcond123");

        nm.condition_id.clear();
        nm.market = Ustr::from("0xmarket456");
        assert_eq!(new_market_dedupe_key(&nm), "market:0xmarket456");

        nm.market = Ustr::from("");
        nm.slug = "btc-updown-5m-window-b".to_string();
        assert_eq!(new_market_dedupe_key(&nm), "slug:btc-updown-5m-window-b");
    }

    fn make_market_resolved(
        condition_id: &str,
        winner_asset_id: &str,
        loser_asset_id: &str,
    ) -> MarketWsMessage {
        MarketWsMessage::MarketResolved(PolymarketMarketResolved {
            id: "resolved-1".to_string(),
            market: Ustr::from(condition_id),
            assets_ids: vec![winner_asset_id.to_string(), loser_asset_id.to_string()],
            winning_asset_id: winner_asset_id.to_string(),
            winning_outcome: if condition_id == TEST_CONDITION_ID {
                "Up"
            } else {
                "Yes"
            }
            .to_string(),
            timestamp: "1700000004000".to_string(),
            tags: vec![],
        })
    }

    fn make_gamma_market_value_with_outcome_prices(
        condition_id: &str,
        clob_token_ids: &str,
        outcome_prices: Option<&str>,
        closed: Option<bool>,
        accepting_orders: Option<bool>,
    ) -> Value {
        let mut value = serde_json::json!({
            "id": "1557558",
            "conditionId": condition_id,
            "questionID": "0xquestion",
            "version": "v1",
            "clobTokenIds": clob_token_ids,
            "outcomes": "[\"Yes\",\"No\"]",
            "question": "Will test pass?",
            "description": null,
            "startDate": null,
            "endDate": null,
            "active": false,
            "closed": closed,
            "acceptingOrders": accepting_orders,
            "enableOrderBook": false,
            "slug": "test-market",
            "events": []
        });

        if let Some(outcome_prices) = outcome_prices {
            value["outcomePrices"] = serde_json::Value::String(outcome_prices.to_string());
        }

        value
    }

    fn make_clob_market_value(
        condition_id: &str,
        winner_token_id: &str,
        loser_token_id: &str,
        closed: bool,
    ) -> Value {
        serde_json::json!({
            "version": "v1",
            "condition_id": condition_id,
            "closed": closed,
            "tokens": [
                {"token_id": winner_token_id, "outcome": "Yes", "winner": true},
                {"token_id": loser_token_id, "outcome": "No", "winner": false}
            ]
        })
    }

    #[derive(Clone, Default)]
    struct TestServerState {
        gamma_response: Arc<tokio::sync::Mutex<Option<Value>>>,
        clob_market_by_condition: Arc<tokio::sync::Mutex<AHashMap<String, Value>>>,
        clob_requests: Arc<AtomicUsize>,
        market_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
        market_cache_probe: Arc<Mutex<Option<CacheProbe>>>,
        market_cache_at_connect: Arc<Mutex<Vec<bool>>>,
        resolution_on_subscribe: Arc<Mutex<Option<Value>>>,
    }

    async fn handle_gamma_markets(State(state): State<TestServerState>) -> Json<Value> {
        let body = state
            .gamma_response
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| serde_json::json!([]));
        Json(body)
    }

    async fn handle_gamma_markets_keyset(State(state): State<TestServerState>) -> Json<Value> {
        let Json(markets) = handle_gamma_markets(State(state)).await;
        Json(serde_json::json!({"markets": markets}))
    }

    async fn handle_clob_market(
        State(state): State<TestServerState>,
        Path(condition_id): Path<String>,
    ) -> (StatusCode, Json<Value>) {
        state.clob_requests.fetch_add(1, Ordering::Relaxed);
        let body = state.clob_market_by_condition.lock().await;
        if let Some(value) = body.get(&condition_id) {
            (StatusCode::OK, Json(value.clone()))
        } else {
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error":"market not found"})),
            )
        }
    }

    async fn handle_market_upgrade(
        ws: WebSocketUpgrade,
        State(state): State<TestServerState>,
    ) -> axum::response::Response {
        let cache_probe = state.market_cache_probe.lock().clone();
        if let Some(cache_probe) = cache_probe {
            state.market_cache_at_connect.lock().push(cache_probe());
        }

        ws.on_upgrade(move |mut socket| async move {
            while let Some(Ok(message)) = socket.next().await {
                match message {
                    AxumWsMessage::Text(text) if text.as_str() == "PING" => {
                        if socket
                            .send(AxumWsMessage::Text("PONG".into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    AxumWsMessage::Text(text) => {
                        let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };

                        let resolution = state.resolution_on_subscribe.lock().clone();
                        let delivers_resolution = payload["custom_feature_enabled"] == true
                            && payload["operation"] != "unsubscribe"
                            && payload["assets_ids"]
                                .as_array()
                                .is_some_and(|ids| ids.iter().any(|id| id == TEST_TOKEN_ID_YES));
                        state.market_payloads.lock().await.push(payload);

                        if delivers_resolution
                            && let Some(resolution) = resolution
                            && socket
                                .send(AxumWsMessage::Text(resolution.to_string().into()))
                                .await
                                .is_err()
                        {
                            break;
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
        })
    }

    async fn start_mock_server(state: TestServerState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind failed");
        let addr = listener.local_addr().expect("local_addr");
        let router = Router::new()
            .route("/markets", get(handle_gamma_markets))
            .route("/markets/keyset", get(handle_gamma_markets_keyset))
            .route("/markets/{condition_id}", get(handle_clob_market))
            .route("/ws/market", get(handle_market_upgrade))
            .with_state(state);

        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") });
        addr
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct ExpiredAutoLoadQuery {
        condition_ids: Option<String>,
        closed: Option<String>,
    }

    #[derive(Clone)]
    struct ExpiredAutoLoadServerState {
        queries: Arc<Mutex<Vec<ExpiredAutoLoadQuery>>>,
        open_response: Value,
        closed_response: Value,
        market_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
    }

    async fn handle_expired_auto_load_markets(
        RawQuery(raw_query): RawQuery,
        State(state): State<ExpiredAutoLoadServerState>,
    ) -> Json<Value> {
        let condition_ids = query_param(raw_query.clone(), "condition_ids");
        let closed = query_param(raw_query, "closed");
        state.queries.lock().push(ExpiredAutoLoadQuery {
            condition_ids,
            closed: closed.clone(),
        });

        if closed.as_deref() == Some("true") {
            Json(state.closed_response)
        } else {
            Json(state.open_response)
        }
    }

    async fn handle_expired_auto_load_markets_keyset(
        raw_query: RawQuery,
        state: State<ExpiredAutoLoadServerState>,
    ) -> Json<Value> {
        let Json(markets) = handle_expired_auto_load_markets(raw_query, state).await;
        Json(serde_json::json!({"markets": markets}))
    }

    async fn handle_expired_auto_load_market_upgrade(
        ws: WebSocketUpgrade,
        State(state): State<ExpiredAutoLoadServerState>,
    ) -> axum::response::Response {
        ws.on_upgrade(move |socket| record_json_ws_payloads(socket, state.market_payloads))
    }

    async fn start_expired_auto_load_test_server(state: ExpiredAutoLoadServerState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind failed");
        let addr = listener.local_addr().expect("local_addr");
        let router = Router::new()
            .route("/markets", get(handle_expired_auto_load_markets))
            .route(
                "/markets/keyset",
                get(handle_expired_auto_load_markets_keyset),
            )
            .route("/ws/market", get(handle_expired_auto_load_market_upgrade))
            .with_state(state);

        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") });
        addr
    }

    #[derive(Clone)]
    struct ScriptedAutoLoadReply {
        status: StatusCode,
        body: Value,
        delay: Duration,
        release: Option<Arc<tokio::sync::Semaphore>>,
    }

    impl ScriptedAutoLoadReply {
        fn ok(body: Value) -> Self {
            Self {
                status: StatusCode::OK,
                body,
                delay: Duration::ZERO,
                release: None,
            }
        }

        fn failed() -> Self {
            Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                body: serde_json::json!({"error": "probe failed"}),
                delay: Duration::ZERO,
                release: None,
            }
        }

        fn delayed(body: Value, delay: Duration) -> Self {
            Self {
                status: StatusCode::OK,
                body,
                delay,
                release: None,
            }
        }

        fn gated(body: Value, release: Arc<tokio::sync::Semaphore>) -> Self {
            Self {
                status: StatusCode::OK,
                body,
                delay: Duration::ZERO,
                release: Some(release),
            }
        }
    }

    #[derive(Clone, Default)]
    struct ScriptedAutoLoadServerState {
        queries: Arc<Mutex<Vec<ExpiredAutoLoadQuery>>>,
        open_replies: Arc<Mutex<VecDeque<ScriptedAutoLoadReply>>>,
        closed_replies: Arc<Mutex<VecDeque<ScriptedAutoLoadReply>>>,
        market_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
        completed_replies: Arc<AtomicUsize>,
    }

    impl ScriptedAutoLoadServerState {
        fn new(
            open_replies: Vec<ScriptedAutoLoadReply>,
            closed_replies: Vec<ScriptedAutoLoadReply>,
        ) -> Self {
            Self {
                queries: Arc::new(Mutex::new(Vec::new())),
                open_replies: Arc::new(Mutex::new(open_replies.into())),
                closed_replies: Arc::new(Mutex::new(closed_replies.into())),
                market_payloads: Arc::new(tokio::sync::Mutex::new(Vec::new())),
                completed_replies: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    async fn next_scripted_auto_load_reply(
        raw_query: Option<String>,
        state: &ScriptedAutoLoadServerState,
    ) -> ScriptedAutoLoadReply {
        let condition_ids = query_param(raw_query.clone(), "condition_ids");
        let closed = query_param(raw_query, "closed");
        state.queries.lock().push(ExpiredAutoLoadQuery {
            condition_ids,
            closed: closed.clone(),
        });

        let replies = if closed.as_deref() == Some("true") {
            &state.closed_replies
        } else {
            &state.open_replies
        };

        replies
            .lock()
            .pop_front()
            .unwrap_or_else(|| ScriptedAutoLoadReply::ok(serde_json::json!([])))
    }

    async fn handle_scripted_auto_load_markets(
        RawQuery(raw_query): RawQuery,
        State(state): State<ScriptedAutoLoadServerState>,
    ) -> Response {
        let reply = next_scripted_auto_load_reply(raw_query, &state).await;
        if !reply.delay.is_zero() {
            tokio::time::sleep(reply.delay).await;
        }

        if let Some(release) = reply.release {
            release
                .acquire()
                .await
                .expect("scripted reply release")
                .forget();
        }

        state.completed_replies.fetch_add(1, Ordering::SeqCst);

        (reply.status, Json(reply.body)).into_response()
    }

    async fn handle_scripted_auto_load_markets_keyset(
        RawQuery(raw_query): RawQuery,
        State(state): State<ScriptedAutoLoadServerState>,
    ) -> Response {
        let reply = next_scripted_auto_load_reply(raw_query, &state).await;
        if !reply.delay.is_zero() {
            tokio::time::sleep(reply.delay).await;
        }

        if let Some(release) = reply.release {
            release
                .acquire()
                .await
                .expect("scripted reply release")
                .forget();
        }

        state.completed_replies.fetch_add(1, Ordering::SeqCst);

        let body = serde_json::json!({"markets": reply.body});
        (reply.status, Json(body)).into_response()
    }

    async fn handle_scripted_auto_load_market_upgrade(
        ws: WebSocketUpgrade,
        State(state): State<ScriptedAutoLoadServerState>,
    ) -> Response {
        ws.on_upgrade(move |socket| record_json_ws_payloads(socket, state.market_payloads))
    }

    async fn start_scripted_auto_load_test_server(
        state: ScriptedAutoLoadServerState,
    ) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind failed");
        let addr = listener.local_addr().expect("local_addr");
        let router = Router::new()
            .route("/markets", get(handle_scripted_auto_load_markets))
            .route(
                "/markets/keyset",
                get(handle_scripted_auto_load_markets_keyset),
            )
            .route("/ws/market", get(handle_scripted_auto_load_market_upgrade))
            .with_state(state);

        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") });
        addr
    }

    fn create_test_client(
        addr: SocketAddr,
    ) -> (
        PolymarketDataClient,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) {
        create_test_client_with_new_markets(addr, false)
    }

    fn create_test_client_with_new_markets(
        addr: SocketAddr,
        subscribe_new_markets: bool,
    ) -> (
        PolymarketDataClient,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) {
        let base_url = format!("http://{addr}");
        let gamma = PolymarketGammaHttpClient::new(Some(base_url), 5, RetryConfig::default())
            .expect("gamma client");
        create_test_client_with_gamma(addr, gamma, subscribe_new_markets)
    }

    fn create_test_client_with_gamma(
        addr: SocketAddr,
        gamma: PolymarketGammaHttpClient,
        subscribe_new_markets: bool,
    ) -> (
        PolymarketDataClient,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(tx);

        let base_url = format!("http://{addr}");
        let clob_public =
            PolymarketClobPublicClient::new(Some(base_url.clone()), 5).expect("clob client");
        let data_api =
            PolymarketDataApiHttpClient::new(Some(base_url.clone()), 5).expect("data api client");

        let ws = PolymarketMarketConnectionPool::new(
            Some(format!("ws://{addr}/ws/market")),
            subscribe_new_markets,
            TransportBackend::default(),
            crate::common::consts::WS_DEFAULT_SUBSCRIPTIONS,
        );

        let config = PolymarketDataClientConfig {
            base_url_http: Some(base_url.clone()),
            base_url_ws: Some(format!("ws://{addr}/ws")),
            base_url_gamma: Some(base_url.clone()),
            base_url_data_api: Some(base_url),
            resolve_poll_enabled: false,
            subscribe_new_markets,
            ..PolymarketDataClientConfig::default()
        };

        let client = PolymarketDataClient::new(
            *POLYMARKET_CLIENT_ID,
            config,
            gamma,
            clob_public,
            data_api,
            ws,
        )
        .unwrap();

        (client, rx)
    }

    fn gated_gamma_client(addr: SocketAddr) -> PolymarketGammaHttpClient {
        PolymarketGammaHttpClient::new(
            Some(format!("http://{addr}")),
            30,
            RetryConfig {
                max_retries: 0,
                ..Default::default()
            },
        )
        .expect("gamma client")
    }

    fn make_local_test_client() -> PolymarketDataClient {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(tx);

        let gamma = PolymarketGammaHttpClient::new(
            Some("http://localhost".to_string()),
            5,
            RetryConfig::default(),
        )
        .expect("gamma client");
        let clob_public = PolymarketClobPublicClient::new(Some("http://localhost".to_string()), 5)
            .expect("clob client");
        let data_api = PolymarketDataApiHttpClient::new(Some("http://localhost".to_string()), 5)
            .expect("data api client");

        let ws = PolymarketMarketConnectionPool::new(
            Some("ws://localhost/ws/market".to_string()),
            false,
            TransportBackend::default(),
            crate::common::consts::WS_DEFAULT_SUBSCRIPTIONS,
        );

        PolymarketDataClient::new(
            *POLYMARKET_CLIENT_ID,
            PolymarketDataClientConfig::default(),
            gamma,
            clob_public,
            data_api,
            ws,
        )
        .unwrap()
    }

    #[rstest]
    fn reset_client_clears_live_tick_state() {
        let mut client = make_local_test_client();
        let token_id = Ustr::from("0xTOKEN_RESET_TICK");
        client.instrument_update_state.lock().record_live_tick(
            token_id,
            "0.005".parse().expect("tick size"),
            UnixNanos::from(1_700_000_001_000_000_000),
        );

        client.reset_client();

        let update_state = client.instrument_update_state.lock();
        assert!(!update_state.contains_live_tick(&token_id));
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

    #[rstest]
    #[case("inactive", false)]
    #[case("active", false)]
    #[case("resolved", true)]
    #[tokio::test]
    async fn v2_websocket_resolution_requires_gamma_finality(
        #[case] status: &str,
        #[case] expected: bool,
        #[values(false, true)] closed: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["closed"] = serde_json::json!(closed);
        market["version"] = serde_json::json!("v2");
        let ids: Vec<String> = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        let outcomes: Vec<String> = from_str(market["outcomes"].as_str().unwrap()).unwrap();
        market["positionIds"] = serde_json::json!(ids);
        market["clobTokenIds"] = serde_json::json!("[\"101\",\"202\"]");
        market["resolutionStatus"] = serde_json::json!(status);
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        let instrument = instrument_from_gamma_fixture(market.clone());

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(if closed {
                serde_json::json!([])
            } else {
                serde_json::json!([market.clone()])
            })],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (ctx, mut data_rx) = make_ws_ctx_with_gamma_base_url(&format!("http://{addr}"));
        cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &instrument);
        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument.id());
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &instrument);

        let MarketWsMessage::MarketResolved(mut message) =
            make_market_resolved(TEST_CONDITION_ID, &ids[0], &ids[1])
        else {
            unreachable!()
        };

        message.winning_outcome = outcomes[0].clone();
        handle_market_message(MarketWsMessage::MarketResolved(message), &ctx);
        wait_until_async(
            || async { ctx.task_group.as_ref().unwrap().all_finished() },
            StdDuration::from_secs(3),
        )
        .await;
        let mut events = Vec::new();
        while let Ok(event) = data_rx.try_recv() {
            events.push(event);
        }

        assert_eq!(
            count_instrument_close_events(&events),
            usize::from(expected)
        );
        assert_eq!(
            ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID),
            expected
        );
        assert_eq!(state.queries.lock().len(), if closed { 2 } else { 1 });
    }

    #[rstest]
    #[case(vec!["101", ""] , "Yes")]
    #[case(vec!["101", "202", "202"], "Yes")]
    #[case(vec!["101", "202"], "")]
    #[case(vec!["101", "0x02"], "Yes")]
    #[case(vec!["101", "101"], "Yes")]
    #[tokio::test]
    async fn market_resolved_rejects_invalid_outcome_mapping(
        #[case] ids: Vec<&str>,
        #[case] outcome: &str,
    ) {
        let (ctx, mut data_rx, instrument_id) = resolution_context("101");
        let instrument = ctx.instruments.get_cloned(&instrument_id).unwrap();
        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument_id);
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &instrument);

        let MarketWsMessage::MarketResolved(mut message) =
            make_market_resolved("0xCOND-BTC", "101", "202")
        else {
            unreachable!()
        };

        message.assets_ids = ids.into_iter().map(str::to_string).collect();
        message.winning_outcome = outcome.into();
        handle_market_message(MarketWsMessage::MarketResolved(message), &ctx);
        ctx.wait_for_tasks().await;
        assert!(data_rx.try_recv().is_err());
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(ctx.resolve_poll_watchlist.read().contains_key("0xCOND-BTC"));
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_emits_grouped_close_and_removes_watch_entry() {
        let (ctx, mut data_rx) = make_ws_ctx();
        let expiration_ns = UnixNanos::from(1_000_000_000);

        let yes = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                market_slug: Some("btc-updown-5m"),
                market_id: Some("1778973900"),
                condition_id: Some("0xCOND-BTC"),
                min_order_size: None,
                neg_risk: None,
                expiration_ns: Some(expiration_ns),
                market_closed: None,
            },
        );

        let no = seed_instrument_with_context(
            &ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                market_slug: Some("btc-updown-5m"),
                market_id: Some("1778973900"),
                condition_id: Some("0xCOND-BTC"),
                min_order_size: None,
                neg_risk: None,
                expiration_ns: Some(expiration_ns),
                market_closed: None,
            },
        );

        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &yes);
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &no);
        for instrument_id in [yes.id(), no.id()] {
            ctx.subscriptions
                .active_instrument_status_subs
                .insert(instrument_id);
            ctx.subscriptions
                .active_instrument_close_subs
                .insert(instrument_id);
        }

        handle_market_message(make_market_resolved("0xCOND-BTC", "101", "202"), &ctx);
        ctx.wait_for_tasks().await;

        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        let statuses = events
            .iter()
            .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
            .count();
        assert_eq!(statuses, 2);
        assert!(ctx.subscriptions.active_instrument_status_subs.is_empty());
        assert!(ctx.subscriptions.active_instrument_close_subs.is_empty());

        let mut yes_close = None;
        let mut no_close = None;

        for event in events {
            if let DataEvent::Data(NautilusData::InstrumentClose(close)) = event {
                if close.instrument_id == yes.id() {
                    yes_close = Some(close);
                } else if close.instrument_id == no.id() {
                    no_close = Some(close);
                }
            }
        }

        let yes_close = yes_close.expect("expected yes close");
        let no_close = no_close.expect("expected no close");
        assert_eq!(yes_close.close_type, InstrumentCloseType::ContractExpired);
        assert_eq!(no_close.close_type, InstrumentCloseType::ContractExpired);
        assert_eq!(
            yes_close.close_price.as_decimal(),
            rust_decimal::Decimal::ONE
        );
        assert_eq!(
            no_close.close_price.as_decimal(),
            rust_decimal::Decimal::ZERO
        );
        assert!(
            !ctx.resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_without_local_watch_does_not_record_terminal_state() {
        let (ctx, mut data_rx) = make_ws_ctx();

        handle_market_message(make_market_resolved("0xCOND-UNRELATED", "101", "202"), &ctx);
        tokio::task::yield_now().await;

        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-UNRELATED")
        );
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_blocks_following_data_and_deduplicates_pending_tasks() {
        let asset_id = "101";
        let loser_asset_id = "202";
        let (ctx, mut data_rx, instrument_id) = resolution_context(asset_id);
        let instrument = ctx
            .instruments
            .get_cloned(&instrument_id)
            .expect("cached instrument");
        ctx.subscriptions
            .active_instrument_status_subs
            .insert(instrument_id);
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));

        let ws_sub_mutex = ctx.subscriptions.ws_sub_mutex.clone();
        let guard = ws_sub_mutex.lock().await;
        let resolved = make_market_resolved("0xCOND-BTC", asset_id, loser_asset_id);
        for _ in 0..8 {
            handle_market_message(resolved.clone(), &ctx);
        }

        handle_market_message(
            make_best_bid_ask("0xCOND-BTC", asset_id, "0.49", "0.51"),
            &ctx,
        );

        assert_eq!(
            ctx.task_group.as_ref().map_or(0, TaskGroup::len),
            1,
            "duplicate resolution messages should share one pending task",
        );
        assert!(emitted_quotes(&mut data_rx).is_empty());

        drop(guard);
        ctx.wait_for_tasks().await;
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_clears_pending_claim_when_forced_cancelled() {
        let (ctx, _data_rx) = make_ws_ctx();

        let instrument = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-BTC"),
                expiration_ns: Some(UnixNanos::from(1_000_000_000)),
                ..SeedInstrumentContext::default()
            },
        );

        ctx.subscriptions
            .active_instrument_status_subs
            .insert(instrument.id());
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));

        let _guard = ctx.subscriptions.ws_sub_mutex.lock().await;
        handle_market_message(make_market_resolved("0xCOND-BTC", "101", "202"), &ctx);
        assert!(ctx.pending_resolutions.contains_key("0xCOND-BTC"));

        ctx.task_group.as_ref().expect("task group").abort();
        ctx.wait_for_tasks().await;

        assert!(ctx.pending_resolutions.is_empty());
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_clears_pending_claim_when_cancelled_before_apply() {
        let asset_id = "101";
        let (ctx, mut data_rx, instrument_id) = resolution_context(asset_id);
        let instrument = ctx.instruments.get_cloned(&instrument_id).unwrap();
        ctx.subscriptions
            .active_instrument_status_subs
            .insert(instrument_id);
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));

        // A queued task may first poll after graceful cancellation, while admission is separate
        ctx.cancellation_token.cancel();
        handle_market_message(make_market_resolved("0xCOND-BTC", asset_id, "202"), &ctx);
        ctx.wait_for_tasks().await;

        assert!(ctx.pending_resolutions.is_empty());
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(
            ctx.subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            ctx.resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_rolls_back_pending_claim_when_task_admission_is_closed() {
        let (ctx, mut data_rx) = make_ws_ctx();

        let instrument = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-BTC"),
                expiration_ns: Some(UnixNanos::from(1_000_000_000)),
                ..SeedInstrumentContext::default()
            },
        );

        ctx.subscriptions
            .active_instrument_status_subs
            .insert(instrument.id());
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));
        ctx.task_group
            .as_ref()
            .expect("task group")
            .begin_shutdown();

        handle_market_message(make_market_resolved("0xCOND-BTC", "101", "202"), &ctx);

        assert!(ctx.pending_resolutions.is_empty());
        assert!(
            ctx.resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_rejects_winner_outside_payload_assets() {
        let (ctx, mut data_rx) = make_ws_ctx();

        let instrument = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-BTC"),
                expiration_ns: Some(UnixNanos::from(1_000_000_000)),
                ..SeedInstrumentContext::default()
            },
        );

        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument.id());
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));

        let MarketWsMessage::MarketResolved(mut resolved) =
            make_market_resolved("0xCOND-BTC", "101", "202")
        else {
            panic!("expected market_resolved")
        };

        resolved.winning_asset_id = "0xTOKEN_FOREIGN".to_string();

        handle_market_message(MarketWsMessage::MarketResolved(resolved), &ctx);
        tokio::task::yield_now().await;

        assert!(
            ctx.resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(ctx.pending_resolutions.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_rejects_assets_unrelated_to_local_condition() {
        let (ctx, mut data_rx) = make_ws_ctx();

        let instrument = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-BTC"),
                expiration_ns: Some(UnixNanos::from(1_000_000_000)),
                ..SeedInstrumentContext::default()
            },
        );

        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument.id());
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));

        let MarketWsMessage::MarketResolved(mut resolved) =
            make_market_resolved("0xCOND-BTC", "0xTOKEN_FOREIGN_A", "0xTOKEN_FOREIGN_B")
        else {
            panic!("expected market_resolved")
        };

        resolved.winning_asset_id = "0xTOKEN_FOREIGN_A".to_string();

        handle_market_message(MarketWsMessage::MarketResolved(resolved), &ctx);
        tokio::task::yield_now().await;

        assert!(
            ctx.resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(ctx.pending_resolutions.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_does_not_settle_pending_intent_outside_payload_assets() {
        let yes_token = "101";
        let (ctx, mut data_rx, instrument_id) = resolution_context(yes_token);
        let instrument = ctx.instruments.get_cloned(&instrument_id).unwrap();
        let missing = InstrumentId::from("0xCOND-BTC-0xTOKEN_MISSING.POLYMARKET");
        for id in [instrument_id, missing] {
            ctx.subscriptions.active_instrument_status_subs.insert(id);
            ctx.subscriptions.active_instrument_close_subs.insert(id);
        }

        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &instrument);
        handle_market_message(make_market_resolved("0xCOND-BTC", yes_token, "202"), &ctx);
        ctx.wait_for_tasks().await;
        let events: Vec<_> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();

        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|event| match event {
            DataEvent::Data(NautilusData::InstrumentStatus(status)) =>
                status.instrument_id == instrument_id,
            DataEvent::Data(NautilusData::InstrumentClose(close)) => {
                close.instrument_id == instrument_id
                    && close.close_price.as_decimal() == rust_decimal::Decimal::ONE
            }
            _ => false,
        }));
        assert!(ctx.subscriptions.active_instrument_status_subs.is_empty());
        assert!(ctx.subscriptions.active_instrument_close_subs.is_empty());
        assert!(ctx.resolve_poll_watchlist.read().is_empty());
        assert!(ctx.pending_resolutions.is_empty());
    }

    #[rstest]
    #[case::partial(false, false)]
    #[case::known_pair(true, false)]
    #[case::pair_loaded_while_pending(true, true)]
    #[tokio::test]
    async fn market_resolved_validates_all_known_legs_at_application(
        #[case] sibling_known: bool,
        #[case] load_sibling_while_pending: bool,
    ) {
        let yes_token = "101";
        let (ctx, mut data_rx, instrument_id) = resolution_context(yes_token);
        let yes = ctx.instruments.get_cloned(&instrument_id).unwrap();
        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument_id);
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &yes);

        let add_sibling = || {
            let no = seed_instrument_with_context(
                &ctx,
                "202",
                Price::from("0.001"),
                Quantity::from("0.01"),
                SeedInstrumentContext {
                    condition_id: Some("0xCOND-BTC"),
                    ..SeedInstrumentContext::default()
                },
            );

            let _guard = ctx.resolve_watch_apply_mutex.lock();
            upsert_resolve_watch_entry_from_instrument(
                &ctx.resolve_poll_watchlist,
                &no,
                PositionId::new("P-KNOWN-NO"),
            );
        };

        if sibling_known && !load_sibling_while_pending {
            add_sibling();
        }

        let guard = ctx.subscriptions.ws_sub_mutex.lock().await;

        let MarketWsMessage::MarketResolved(mut resolved) =
            make_market_resolved("0xCOND-BTC", yes_token, "303")
        else {
            panic!("expected market_resolved")
        };

        resolved.winning_asset_id = "303".to_string();
        resolved.winning_outcome = "No".to_string();
        handle_market_message(MarketWsMessage::MarketResolved(resolved), &ctx);

        if load_sibling_while_pending {
            assert!(ctx.pending_resolutions.contains_key("0xCOND-BTC"));
            add_sibling();
        }

        drop(guard);
        ctx.wait_for_tasks().await;

        assert!(ctx.pending_resolutions.is_empty());

        if sibling_known {
            assert!(
                !ctx.subscriptions
                    .closed_condition_ids
                    .lock()
                    .contains("0xCOND-BTC")
            );
            assert_eq!(
                ctx.resolve_poll_watchlist
                    .read()
                    .get(&"0xCOND-BTC".to_string())
                    .unwrap()
                    .tracked
                    .len(),
                2
            );
            assert!(
                ctx.subscriptions
                    .active_instrument_close_subs
                    .contains(&instrument_id)
            );
            assert!(data_rx.try_recv().is_err());
        } else {
            let DataEvent::Data(NautilusData::InstrumentClose(close)) = data_rx.try_recv().unwrap()
            else {
                panic!("expected close for the known losing leg")
            };

            assert_eq!(close.instrument_id, instrument_id);
            assert_eq!(close.close_price.as_decimal(), rust_decimal::Decimal::ZERO);
            assert!(
                ctx.subscriptions
                    .closed_condition_ids
                    .lock()
                    .contains("0xCOND-BTC")
            );
            assert!(data_rx.try_recv().is_err());
        }
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_reconciles_normal_data_sibling_token() {
        let (ctx, _data_rx) = make_ws_ctx();
        let yes = seed_resolution_instrument(&ctx, "101", UnixNanos::from(1_000_000_000));
        let no = seed_resolution_instrument(&ctx, "202", UnixNanos::from(1_000_000_000));

        ctx.subscriptions
            .active_instrument_status_subs
            .insert(yes.id());
        ctx.subscriptions.active_quote_subs.insert(no.id());
        ctx.subscriptions.active_delta_subs.insert(no.id());
        let closed_recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, no.id())
            .unwrap();
        let other_id = InstrumentId::from("0xOTHER-0xTOKEN.POLYMARKET");
        ctx.subscriptions.active_delta_subs.insert(other_id);
        let other_recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, other_id)
            .unwrap();
        ctx.subscriptions
            .book_integrity
            .lock()
            .entry(no.id())
            .or_default();
        ctx.subscriptions
            .book_integrity
            .lock()
            .entry(other_id)
            .or_default();
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &yes,
        ));

        for token_id in [yes.raw_symbol().as_str(), no.raw_symbol().as_str()] {
            ctx.subscriptions
                .ws_open_tokens
                .insert(Ustr::from(token_id));
        }

        handle_market_message(
            make_market_resolved(
                "0xCOND-BTC",
                yes.raw_symbol().as_str(),
                no.raw_symbol().as_str(),
            ),
            &ctx,
        );
        ctx.wait_for_tasks().await;

        assert!(ctx.subscriptions.ws_open_tokens.is_empty());
        assert!(!ctx.subscriptions.active_quote_subs.contains(&no.id()));
        assert!(!ctx.subscriptions.active_delta_subs.contains(&no.id()));
        assert!(closed_recovery.cancellation.is_cancelled());
        assert!(!other_recovery.cancellation.is_cancelled());
        assert_eq!(
            ctx.subscriptions
                .book_integrity
                .lock()
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![other_id],
        );
        assert!(ctx.subscriptions.active_delta_subs.contains(&other_id));
        assert!(
            ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
    }

    #[rstest]
    #[tokio::test]
    async fn unsubscribing_untracked_sibling_during_resolution_is_safe() {
        let state = TestServerState::default();
        let addr = start_mock_server(state).await;
        let (mut client, _data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);
        let watched = seed_resolution_instrument(&ws_ctx, "101", UnixNanos::from(1_000_000_000));
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &watched,
            PositionId::new("P-PENDING-UNSUBSCRIBE"),
        );
        let pending_id = InstrumentId::from("0xCOND-BTC-0xTOKEN_PENDING.POLYMARKET");
        client
            .subscriptions
            .active_instrument_status_subs
            .insert(pending_id);

        handle_market_message(
            make_market_resolved("0xCOND-BTC", watched.raw_symbol().as_str(), "202"),
            &ws_ctx,
        );
        client
            .unsubscribe_instrument_status(&UnsubscribeInstrumentStatus::new(
                pending_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("unsubscribe pending status");
        wait_until_async(
            || {
                let client = &client;
                async move { !client.pending_resolutions.contains_key("0xCOND-BTC") }
            },
            StdDuration::from_secs(2),
        )
        .await;

        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn duplicate_market_resolved_after_watch_removal_is_a_noop() {
        let (ctx, mut data_rx) = make_ws_ctx();

        let yes = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-BTC"),
                expiration_ns: Some(UnixNanos::from(1_000_000_000)),
                ..SeedInstrumentContext::default()
            },
        );

        update_resolve_watchlist_from_position_event_serialized(
            &ctx.resolve_watch_apply_mutex,
            &ctx.subscriptions.closed_condition_ids,
            &ctx.resolve_poll_watchlist,
            &ctx.instruments,
            None,
            &stub_position_opened_event(yes.id()),
        );

        let resolved = make_market_resolved("0xCOND-BTC", "101", "202");
        handle_market_message(resolved.clone(), &ctx);
        ctx.wait_for_tasks().await;
        let _ = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        handle_market_message(resolved, &ctx);
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_emit_failure_merges_watch_entry_back() {
        let (ctx, data_rx) = make_ws_ctx();
        let expiration_ns = UnixNanos::from(1_000_000_000);

        let yes = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                market_slug: Some("btc-updown-5m"),
                market_id: Some("1778973900"),
                condition_id: Some("0xCOND-BTC"),
                min_order_size: None,
                neg_risk: None,
                expiration_ns: Some(expiration_ns),
                market_closed: None,
            },
        );

        let no = seed_instrument_with_context(
            &ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                market_slug: Some("btc-updown-5m"),
                market_id: Some("1778973900"),
                condition_id: Some("0xCOND-BTC"),
                min_order_size: None,
                neg_risk: None,
                expiration_ns: Some(expiration_ns),
                market_closed: None,
            },
        );

        update_resolve_watchlist_from_position_event_serialized(
            &ctx.resolve_watch_apply_mutex,
            &ctx.subscriptions.closed_condition_ids,
            &ctx.resolve_poll_watchlist,
            &ctx.instruments,
            None,
            &stub_position_opened_event(yes.id()),
        );
        update_resolve_watchlist_from_position_event_serialized(
            &ctx.resolve_watch_apply_mutex,
            &ctx.subscriptions.closed_condition_ids,
            &ctx.resolve_poll_watchlist,
            &ctx.instruments,
            None,
            &stub_position_opened_event(no.id()),
        );

        drop(data_rx);

        handle_market_message(make_market_resolved("0xCOND-BTC", "101", "202"), &ctx);
        ctx.wait_for_tasks().await;

        let watchlist = ctx.resolve_poll_watchlist.read();
        let entry = watchlist
            .get("0xCOND-BTC")
            .expect("expected watch entry restored after emit failure");
        assert_eq!(entry.tracked.len(), 2);
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_manual_fallback_resolves_paused_entries() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-REQ",
                "[\"101\",\"202\"]",
                Some("[\"1\",\"0\"]"),
                Some(true),
                Some(false),
            )
        ]));
        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(1_000_000_000);

        let inst_yes = seed_instrument_with_context(
            &ws_ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        let inst_no = seed_instrument_with_context(
            &ws_ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_yes,
            PositionId::new("P-1"),
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_no,
            PositionId::new("P-2"),
        );
        client
            .subscriptions
            .ws_open_tokens
            .insert(Ustr::from(inst_yes.raw_symbol().as_str()));
        client
            .subscriptions
            .ws_open_tokens
            .insert(Ustr::from(inst_no.raw_symbol().as_str()));
        pause_resolve_watch_entries(
            &client.resolve_poll_watchlist,
            &["0xCOND-REQ".to_string()],
            UnixNanos::from(u64::MAX),
            DurationNanos::ZERO,
        );

        let request = RequestCustomData::new(
            ClientId::from("POLYMARKET"),
            DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        client.request_data(request).expect("request_data");

        wait_until_async(
            || async {
                !client
                    .resolve_poll_watchlist
                    .read()
                    .contains_key(&"0xCOND-REQ".to_string())
            },
            StdDuration::from_secs(5),
        )
        .await;

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(2), |events| {
            events.iter().any(is_resolve_response) && count_instrument_close_events(events) >= 2
        })
        .await;

        assert!(
            events.iter().any(is_resolve_response),
            "expected custom data response, received: {events:?}"
        );

        let response = events
            .iter()
            .find_map(|event| match event {
                DataEvent::Response(DataResponse::Data(response)) => Some(response),
                _ => None,
            })
            .expect("expected custom data response");

        let custom = response
            .data
            .as_ref()
            .downcast_ref::<ModelCustomData>()
            .expect("expected CustomData response payload");
        assert_eq!(custom.data_type.type_name(), RESOLVE_REQUEST_TYPE_NAME);
        let summary = custom
            .data
            .as_any()
            .downcast_ref::<PolymarketResolveRequestSummaryData>()
            .expect("expected resolve summary payload");
        assert_eq!(
            summary.emitted_condition_ids,
            vec!["0xCOND-REQ".to_string()]
        );
        let closes = count_instrument_close_events(&events);
        assert_eq!(closes, 2);
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-REQ")
        );
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        let terminal_instrument_id = InstrumentId::from("0xCOND-REQ-101.POLYMARKET");
        assert!(!client.subscriptions.add_resolution_subscription_intent(
            terminal_instrument_id,
            super::super::subscriptions::SubscriptionKind::Status,
        ));
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-REQ".to_string())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_manual_fallback_with_auto_poll_disabled_resolves_expired_entries() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-REQ",
                "[\"101\",\"202\"]",
                Some("[\"1\",\"0\"]"),
                Some(true),
                Some(false),
            )
        ]));
        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(
            client
                .clock
                .get_time_ns()
                .as_u64()
                .saturating_sub(60_000_000_000),
        );

        let inst_yes = seed_instrument_with_context(
            &ws_ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        let inst_no = seed_instrument_with_context(
            &ws_ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_yes,
            PositionId::new("P-1"),
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_no,
            PositionId::new("P-2"),
        );

        let request = RequestCustomData::new(
            ClientId::from("POLYMARKET"),
            DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        client.request_data(request).expect("request_data");

        wait_until_async(
            || async {
                !client
                    .resolve_poll_watchlist
                    .read()
                    .contains_key(&"0xCOND-REQ".to_string())
            },
            StdDuration::from_secs(5),
        )
        .await;

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(2), |events| {
            events.iter().any(is_resolve_response) && count_instrument_close_events(events) >= 2
        })
        .await;

        let closes = count_instrument_close_events(&events);
        assert_eq!(closes, 2);
    }

    #[rstest]
    #[case(Some("v2"))]
    #[case(None)]
    #[case(Some("unknown"))]
    #[tokio::test]
    async fn gamma_protocol_evidence_cannot_fall_back_to_ctf(#[case] version: Option<&str>) {
        let mut market = gamma_market_future_closed_fixture_value();
        market["version"] = serde_json::json!(version);
        market["positionIds"] = serde_json::json!(["101", "202"]);
        market["resolutionStatus"] = serde_json::json!("active");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([market]));
        state.clob_market_by_condition.lock().await.insert(
            TEST_CONDITION_ID.into(),
            make_clob_market_value(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO, true),
        );
        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let stats = fetch_and_apply_resolutions_by_condition_ids(
            client.provider.http_client(),
            &client.clob_public_client,
            &client.resolution_context(),
            &[TEST_CONDITION_ID.into()],
            ResolveBatchErrorMode::Continue,
            true,
            true,
        )
        .await;
        assert_eq!(stats.fetched_markets, 1);
        assert_eq!(stats.resolved_markets, 0);
        assert_eq!(stats.clob_fallback_successes, 0);
        assert!(
            !client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn resolution_fallback_backs_off_missing_markets(
        #[values("gamma", "clob", "manual")] recovery: &str,
    ) {
        let state = TestServerState::default();
        let mut missing = make_gamma_market_value_with_outcome_prices(
            "0xMISSING",
            "[\"101\",\"202\"]",
            None,
            Some(false),
            Some(false),
        );
        let mut healthy = missing.clone();
        healthy["conditionId"] = "0xHEALTHY".into();
        healthy["clobTokenIds"] = "[\"303\",\"404\"]".into();
        healthy["closed"] = true.into();
        healthy["outcomePrices"] = "[\"1\",\"0\"]".into();
        *state.gamma_response.lock().await = Some(serde_json::json!([healthy.clone()]));
        let addr = start_mock_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let clock = Box::leak(Box::new(AtomicTime::new(false, UnixNanos::default())));
        let mut ctx = client.resolution_context();
        ctx.clock = clock;

        for market in [missing.clone(), healthy] {
            let instrument = instrument_from_gamma_fixture(market);
            cache_instrument_unchecked(
                &ctx.instruments,
                &ctx.subscriptions.token_meta,
                &instrument,
            );
            upsert_resolve_watch_entry_from_instrument(
                &ctx.watchlist,
                &instrument,
                PositionId::new(instrument.raw_symbol().as_str()),
            );
        }

        let poll = async |backoff_clob| {
            let condition_ids = ctx.watchlist.read().keys().cloned().collect::<Vec<_>>();
            fetch_and_apply_resolutions_by_condition_ids(
                client.provider.http_client(),
                &client.clob_public_client,
                &ctx,
                &condition_ids,
                ResolveBatchErrorMode::Continue,
                false,
                backoff_clob,
            )
            .await
        };

        let stats = poll(true).await;
        assert_eq!(stats.emitted_condition_ids, vec!["0xHEALTHY"]);
        assert_eq!(stats.failed_condition_ids, vec!["0xMISSING"]);
        *state.gamma_response.lock().await = None;
        let second = DurationNanos::from_secs(1);
        for (attempt, delay) in [60, 120, 240, 480, 900, 900].into_iter().enumerate() {
            clock.increment_time(second * (delay - 1)).unwrap();
            poll(true).await;
            assert_eq!(state.clob_requests.load(Ordering::Relaxed), attempt + 1);
            clock.increment_time(second).unwrap();
            assert_eq!(poll(true).await.failed_condition_ids, vec!["0xMISSING"]);
            assert_eq!(state.clob_requests.load(Ordering::Relaxed), attempt + 2);
        }

        if recovery == "gamma" {
            missing["closed"] = true.into();
            missing["outcomePrices"] = "[\"1\",\"0\"]".into();
            *state.gamma_response.lock().await = Some(serde_json::json!([missing]));
        } else {
            state.clob_market_by_condition.lock().await.insert(
                "0xMISSING".into(),
                make_clob_market_value("0xMISSING", "101", "202", false),
            );

            if recovery == "clob" {
                clock.increment_time(second * 900).unwrap();
                assert!(poll(true).await.emitted_condition_ids.is_empty());
            }

            state.clob_market_by_condition.lock().await.insert(
                "0xMISSING".into(),
                make_clob_market_value("0xMISSING", "101", "202", true),
            );
        }

        assert_eq!(
            poll(recovery != "manual").await.emitted_condition_ids,
            vec!["0xMISSING"]
        );
        assert!(ctx.watchlist.read().is_empty());
        assert_eq!(
            count_instrument_close_events(&from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>()),
            2
        );
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_manual_fallback_uses_clob_when_gamma_is_not_strict() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-REQ",
                "[\"101\",\"202\"]",
                Some("[\"0.58\",\"0.42\"]"),
                Some(true),
                Some(false),
            )
        ]));
        state.clob_market_by_condition.lock().await.insert(
            "0xCOND-REQ".to_string(),
            make_clob_market_value("0xCOND-REQ", "101", "202", true),
        );

        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(
            client
                .clock
                .get_time_ns()
                .as_u64()
                .saturating_sub(60_000_000_000),
        );

        let inst_yes = seed_instrument_with_context(
            &ws_ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        let inst_no = seed_instrument_with_context(
            &ws_ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_yes,
            PositionId::new("P-1"),
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_no,
            PositionId::new("P-2"),
        );

        let request = RequestCustomData::new(
            ClientId::from("POLYMARKET"),
            DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        client.request_data(request).expect("request_data");

        wait_until_async(
            || async {
                !client
                    .resolve_poll_watchlist
                    .read()
                    .contains_key(&"0xCOND-REQ".to_string())
            },
            StdDuration::from_secs(5),
        )
        .await;

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(2), |events| {
            events.iter().any(is_resolve_response) && count_instrument_close_events(events) >= 2
        })
        .await;

        let response = events
            .iter()
            .find_map(|event| match event {
                DataEvent::Response(DataResponse::Data(response)) => Some(response),
                _ => None,
            })
            .expect("expected custom data response");

        let custom = response
            .data
            .as_ref()
            .downcast_ref::<ModelCustomData>()
            .expect("expected CustomData response payload");
        let summary = custom
            .data
            .as_any()
            .downcast_ref::<PolymarketResolveRequestSummaryData>()
            .expect("expected resolve summary payload");
        assert_eq!(summary.resolved_markets, 1);
        assert_eq!(summary.skipped_non_binary_markets, 1);
        assert_eq!(summary.clob_fallback_successes, 1);
        assert_eq!(
            summary.emitted_condition_ids,
            vec!["0xCOND-REQ".to_string()]
        );

        let closes = count_instrument_close_events(&events);
        assert_eq!(closes, 2);
    }

    #[rstest]
    #[tokio::test]
    async fn resolve_fallback_clob_success_after_gamma_error_does_not_mark_failed() {
        let state = TestServerState::default();
        state.clob_market_by_condition.lock().await.insert(
            "0xCOND-REQ".to_string(),
            make_clob_market_value("0xCOND-REQ", "101", "202", true),
        );

        let addr = start_mock_server(state).await;
        let (client, _data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(
            client
                .clock
                .get_time_ns()
                .as_u64()
                .saturating_sub(60_000_000_000),
        );

        let inst_yes = seed_instrument_with_context(
            &ws_ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        let inst_no = seed_instrument_with_context(
            &ws_ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_yes,
            PositionId::new("P-1"),
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_no,
            PositionId::new("P-2"),
        );

        let failing_gamma = PolymarketGammaHttpClient::new(
            Some("http://127.0.0.1:1".to_string()),
            1,
            RetryConfig {
                max_retries: 0,
                initial_delay_ms: 1,
                max_delay_ms: 1,
                backoff_factor: 1.0,
                jitter_ms: 0,
                operation_timeout_ms: Some(200),
                immediate_first: true,
                max_elapsed_ms: Some(200),
            },
        )
        .expect("gamma client");

        let stats = fetch_and_apply_resolutions_by_condition_ids(
            &failing_gamma,
            &client.clob_public_client,
            &ws_ctx.resolve_context(),
            &["0xCOND-REQ".to_string()],
            ResolveBatchErrorMode::StopOnFirstError,
            true,
            true,
        )
        .await;

        assert_eq!(stats.resolved_markets, 1);
        assert_eq!(stats.clob_fallback_successes, 1);
        assert_eq!(stats.emitted_condition_ids, vec!["0xCOND-REQ".to_string()]);
        assert!(stats.failed_condition_ids.is_empty());
        assert_eq!(stats.error, None);
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_explicit_multiple_condition_ids_resolves_all_requested_conditions() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-A",
                "[\"301\",\"302\"]",
                Some("[\"1\",\"0\"]"),
                Some(true),
                Some(false),
            ),
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-B",
                "[\"401\",\"402\"]",
                Some("[\"1\",\"0\"]"),
                Some(true),
                Some(false),
            )
        ]));
        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(1_000_000_000);

        let instruments = [
            seed_instrument_with_context(
                &ws_ctx,
                "301",
                Price::from("0.001"),
                Quantity::from("0.01"),
                SeedInstrumentContext {
                    condition_id: Some("0xCOND-A"),
                    expiration_ns: Some(expiration_ns),
                    ..SeedInstrumentContext::default()
                },
            ),
            seed_instrument_with_context(
                &ws_ctx,
                "302",
                Price::from("0.001"),
                Quantity::from("0.01"),
                SeedInstrumentContext {
                    condition_id: Some("0xCOND-A"),
                    expiration_ns: Some(expiration_ns),
                    ..SeedInstrumentContext::default()
                },
            ),
            seed_instrument_with_context(
                &ws_ctx,
                "401",
                Price::from("0.001"),
                Quantity::from("0.01"),
                SeedInstrumentContext {
                    condition_id: Some("0xCOND-B"),
                    expiration_ns: Some(expiration_ns),
                    ..SeedInstrumentContext::default()
                },
            ),
            seed_instrument_with_context(
                &ws_ctx,
                "402",
                Price::from("0.001"),
                Quantity::from("0.01"),
                SeedInstrumentContext {
                    condition_id: Some("0xCOND-B"),
                    expiration_ns: Some(expiration_ns),
                    ..SeedInstrumentContext::default()
                },
            ),
        ];

        for instrument in &instruments {
            upsert_resolve_watch_entry_from_instrument(
                &client.resolve_poll_watchlist,
                instrument,
                PositionId::new("P-1"),
            );
        }

        let params = Params::new(
            [(
                "condition_ids".to_string(),
                serde_json::json!(["0xCOND-A", "0xCOND-B"]),
            )]
            .into(),
        );

        let request = RequestCustomData::new(
            ClientId::from("POLYMARKET"),
            DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            Some(params),
        );

        client.request_data(request).expect("request_data");

        wait_until_async(
            || async {
                let watchlist = client.resolve_poll_watchlist.read();
                !watchlist.contains_key("0xCOND-A") && !watchlist.contains_key("0xCOND-B")
            },
            StdDuration::from_secs(5),
        )
        .await;

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(2), |events| {
            events.iter().any(is_resolve_response) && count_instrument_close_events(events) >= 4
        })
        .await;

        let response = events
            .iter()
            .find_map(|event| match event {
                DataEvent::Response(DataResponse::Data(response)) => Some(response),
                _ => None,
            })
            .expect("expected custom data response");

        let custom = response
            .data
            .as_ref()
            .downcast_ref::<ModelCustomData>()
            .expect("expected CustomData response payload");
        let summary = custom
            .data
            .as_any()
            .downcast_ref::<PolymarketResolveRequestSummaryData>()
            .expect("expected resolve summary payload");
        assert_eq!(
            summary.requested_condition_ids,
            vec!["0xCOND-A".to_string(), "0xCOND-B".to_string()]
        );
        assert_eq!(summary.resolved_markets, 2);
        assert_eq!(
            summary.emitted_condition_ids,
            vec!["0xCOND-A".to_string(), "0xCOND-B".to_string()]
        );

        let closes = count_instrument_close_events(&events);
        assert_eq!(closes, 4);
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_fails_when_shutdown_interrupts_resolution_application() {
        let condition_id = "0xCOND-REQ";
        let market = make_gamma_market_value_with_outcome_prices(
            condition_id,
            "[\"301\",\"302\"]",
            Some("[\"1\",\"0\"]"),
            Some(true),
            Some(false),
        );

        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([market]));
        let addr = start_mock_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        let apply_mutex = client.resolve_watch_apply_mutex.clone();
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let lock_task = tokio::task::spawn_blocking(move || {
            let _guard = apply_mutex.lock();
            locked_tx.send(()).unwrap();
            let _ = release_rx.blocking_recv();
        });

        locked_rx.await.unwrap();
        let params = Params::new([("condition_id".to_string(), condition_id.into())].into());
        let data_type = DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None);
        let request_id = UUID4::new();

        let request = RequestCustomData::new(
            client.client_id,
            data_type,
            None,
            None,
            None,
            request_id,
            UnixNanos::default(),
            Some(params),
        );

        client.request_data(request).unwrap();
        wait_until_async(
            || async { client.pending_resolutions.contains_key(condition_id) },
            StdDuration::from_secs(3),
        )
        .await;

        client.stop().unwrap();
        release_tx.send(()).unwrap();
        lock_task.await.unwrap();
        client.disconnect().await.unwrap();

        let event = data_rx.try_recv().unwrap();

        let DataEvent::RequestFailed(failure) = event else {
            panic!("expected failed resolve request after shutdown, was {event:?}");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, "Polymarket resolve request cancelled");
        assert!(failure.response.is_none());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_explicit_invalid_selector_does_not_fallback_to_watchlist() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-REQ",
                "[\"101\",\"202\"]",
                Some("[\"1\",\"0\"]"),
                Some(true),
                Some(false),
            )
        ]));
        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(1_000_000_000);

        let inst_yes = seed_instrument_with_context(
            &ws_ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        let inst_no = seed_instrument_with_context(
            &ws_ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_yes,
            PositionId::new("P-1"),
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_no,
            PositionId::new("P-2"),
        );
        pause_resolve_watch_entries(
            &client.resolve_poll_watchlist,
            &["0xCOND-REQ".to_string()],
            UnixNanos::from(u64::MAX),
            DurationNanos::ZERO,
        );

        let params = Params::new(
            [(
                "instrument_ids".to_string(),
                serde_json::json!(["BTCUSDT-PERP.BINANCE"]),
            )]
            .into(),
        );

        let request = RequestCustomData::new(
            ClientId::from("POLYMARKET"),
            DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            Some(params),
        );

        client.request_data(request).expect("request_data");

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(2), |events| {
            events.iter().any(is_resolve_response)
        })
        .await;

        let response = events
            .iter()
            .find_map(|event| match event {
                DataEvent::Response(DataResponse::Data(response)) => Some(response),
                _ => None,
            })
            .expect("expected custom data response");

        let custom = response
            .data
            .as_ref()
            .downcast_ref::<ModelCustomData>()
            .expect("expected CustomData response payload");
        let summary = custom
            .data
            .as_any()
            .downcast_ref::<PolymarketResolveRequestSummaryData>()
            .expect("expected resolve summary payload");
        assert!(!summary.used_watchlist_fallback);
        assert_eq!(summary.requested_condition_ids, Vec::<String>::new());
        assert!(summary.error.is_some());

        let closes = count_instrument_close_events(&events);
        assert_eq!(closes, 0);
        assert!(
            client
                .resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-REQ".to_string())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn resolve_poll_task_emits_grouped_close_for_expired_watch_entries() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-POLL",
                "[\"101\",\"202\"]",
                None,
                Some(false),
                Some(false),
            )
        ]));
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.resolve_poll_enabled = true;
        client.config.resolve_poll_interval_secs = 1;
        client.config.resolve_poll_grace_secs = 0;
        client.config.resolve_poll_max_wait_secs = 300;

        let ws_ctx = make_client_ws_ctx(&client);
        let expiration_ns = UnixNanos::from(
            client
                .clock
                .get_time_ns()
                .as_u64()
                .saturating_sub(1_000_000_000),
        );
        let market = state.gamma_response.lock().await.as_ref().unwrap()[0].clone();
        let mut instruments = instruments_from_gamma_fixture(market);
        for instrument in &mut instruments {
            if let InstrumentAny::BinaryOption(binary) = instrument {
                binary.expiration_ns = expiration_ns;
                set_market_closed(binary, false);
            }

            cache_instrument_unchecked(
                &ws_ctx.instruments,
                &ws_ctx.subscriptions.token_meta,
                instrument,
            );
        }

        let inst_yes = instruments.remove(0);
        let inst_no = instruments.remove(0);
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_yes,
            PositionId::new("P-1"),
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_no,
            PositionId::new("P-2"),
        );

        client.register_resolve_poll_task().unwrap();
        tokio::time::sleep(StdDuration::from_millis(200)).await;
        state.gamma_response.lock().await.as_mut().unwrap()[0]["closed"] = true.into();

        wait_until_async(
            || async {
                let loaded = client.instruments.load();
                let closed = loaded
                    .get(&inst_yes.id())
                    .map(crate::filters::market_closed);
                closed == Some(Some(true))
            },
            StdDuration::from_secs(5),
        )
        .await;

        state.gamma_response.lock().await.as_mut().unwrap()[0]["outcomePrices"] =
            serde_json::json!("[1,0]");

        wait_until_async(
            || async {
                !client
                    .resolve_poll_watchlist
                    .read()
                    .contains_key(&"0xCOND-POLL".to_string())
            },
            StdDuration::from_secs(5),
        )
        .await;

        client.cancellation_token.cancel();
        client
            .await_tasks_with_timeout(tokio::time::Duration::from_secs(1))
            .await
            .expect("new market fetch tasks terminated");

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(1), |events| {
            count_instrument_close_events(events) >= 2
        })
        .await;

        let closes = count_instrument_close_events(&events);

        assert_eq!(closes, 2);
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-POLL".to_string())
        );
    }

    #[rstest]
    #[case::quotes(false)]
    #[case::book_deltas(true)]
    #[tokio::test]
    async fn auto_load_data_subscription_caches_before_ws_subscribe(#[case] deltas: bool) {
        let state = TestServerState::default();
        let market = gamma_market_recheck_fixture_value();
        *state.gamma_response.lock().await = Some(serde_json::json!([market.clone()]));
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let instrument_id = fixture_yes_instrument_id();
        let instruments = client.instruments.clone();
        *state.market_cache_probe.lock() = Some(Arc::new(move || {
            instruments.load().contains_key(&instrument_id)
        }));

        assert_eq!(client.ws_client.connection_count(), 0);

        let result = if deltas {
            client.subscribe_book_deltas(SubscribeBookDeltas::new(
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
        } else {
            client.subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
        };

        result.expect("subscription should queue auto-load");

        wait_until_async(
            || {
                let state = state.clone();
                async move { !state.market_payloads.lock().await.is_empty() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let emitted_instrument = tokio::time::timeout(StdDuration::from_secs(1), async {
            loop {
                match data_rx.recv().await {
                    Some(DataEvent::Data(NautilusData::Instrument(instrument)))
                        if instrument.id() == instrument_id =>
                    {
                        return instrument;
                    }
                    Some(_) => {}
                    None => panic!("data event channel closed before instrument publication"),
                }
            }
        })
        .await
        .expect("timed out waiting for instrument publication");

        let payloads = state.market_payloads.lock().await.clone();
        let cache_at_connect = state.market_cache_at_connect.lock().clone();
        let cached_instrument = client
            .instruments
            .load()
            .get(&instrument_id)
            .cloned()
            .expect("instrument should be cached");
        client
            .ws_client
            .disconnect()
            .await
            .expect("disconnect failed");

        assert_eq!(emitted_instrument.raw_symbol().as_str(), TEST_TOKEN_ID_YES);
        assert_eq!(cached_instrument.raw_symbol().as_str(), TEST_TOKEN_ID_YES);

        for instrument in [&emitted_instrument, &cached_instrument] {
            let InstrumentAny::BinaryOption(binary) = instrument else {
                unreachable!()
            };

            assert_eq!(binary.event_id.map(|id| id.as_str()), Some("260654"));
            assert_eq!(
                serde_json::from_str::<Value>(
                    binary
                        .info
                        .as_ref()
                        .unwrap()
                        .get_str("gamma_market")
                        .unwrap()
                )
                .unwrap(),
                market
            );
        }

        assert_eq!(
            client
                .subscriptions
                .active_delta_subs
                .contains(&instrument_id),
            deltas
        );
        assert_eq!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id),
            !deltas
        );
        assert!(
            !client
                .subscriptions
                .order_books
                .contains_key(&instrument_id)
        );
        assert_eq!(cache_at_connect, vec![true]);
        assert_eq!(
            payloads,
            vec![serde_json::json!({
                "assets_ids": [TEST_TOKEN_ID_YES],
                "type": "market",
                "initial_dump": true,
            })],
        );
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_reports_closed_receiver_and_keeps_instruments() {
        if super::super::test_logging::run_in_isolated_process() {
            return;
        }

        let _capture = super::super::test_logging::capture_logs().await;
        let state = TestServerState::default();
        *state.gamma_response.lock().await =
            Some(serde_json::json!([gamma_market_recheck_fixture_value()]));
        let addr = start_mock_server(state).await;
        let (mut client, data_rx) = create_test_client(addr);
        drop(data_rx);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;
        client.ws_client.disconnect().await.unwrap();

        let expected_ids =
            AHashSet::from_iter([fixture_yes_instrument_id(), fixture_no_instrument_id()]);
        let cached_ids = client
            .instruments
            .load()
            .keys()
            .copied()
            .collect::<AHashSet<_>>();
        let mut errors = super::super::test_logging::messages()
            .into_iter()
            .filter_map(|(level, message)| (level == log::Level::Error).then_some(message))
            .collect::<Vec<_>>();
        errors.sort();
        let mut expected_errors = expected_ids
            .iter()
            .map(|id| format!("Failed to emit auto-loaded instrument {id}: channel closed"))
            .collect::<Vec<_>>();
        expected_errors.sort();

        assert_eq!(cached_ids, expected_ids);
        assert_eq!(errors, expected_errors);
        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_closed_future_instrument_retires_without_retrying() {
        let filter_calls = Arc::new(AtomicUsize::new(0));

        let state = ExpiredAutoLoadServerState {
            queries: Arc::new(Mutex::new(Vec::new())),
            open_response: serde_json::json!([]),
            closed_response: serde_json::json!([gamma_market_future_closed_fixture_value()]),
            market_payloads: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        };

        let addr = start_expired_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        let filter_calls_clone = filter_calls.clone();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "count-calls",
            move |_| {
                filter_calls_clone.fetch_add(1, Ordering::SeqCst);
                true
            },
        )));

        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 3;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;

        let instrument_id = fixture_yes_instrument_id();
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
            .expect("subscribe_quotes should queue auto-load");

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&instrument_id)
                        && client.subscriptions.pending_auto_loads.lock().is_empty()
                        && !client.auto_load_scheduled.load(Ordering::Acquire)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            *state.queries.lock(),
            vec![
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
            ],
        );
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert_eq!(filter_calls.load(Ordering::SeqCst), 0);
        assert!(data_rx.try_recv().is_err());
        assert!(state.market_payloads.lock().await.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_closed_condition_retires_live_sibling_instrument() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
            vec![ScriptedAutoLoadReply::delayed(
                serde_json::json!([gamma_market_future_closed_fixture_value()]),
                Duration::from_millis(200),
            )],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let sibling = instruments_from_gamma_fixture(gamma_market_recheck_fixture_value())
            .into_iter()
            .find(|instrument| instrument.id() == fixture_no_instrument_id())
            .expect("No sibling instrument");
        let sibling_id = sibling.id();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &sibling,
        );
        client
            .subscribe_quotes(SubscribeQuotes::new(
                sibling_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("cached sibling subscription");
        wait_until_async(
            || {
                let state = state.clone();
                async move { !state.market_payloads.lock().await.is_empty() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.subscriptions.active_delta_subs.insert(sibling_id);
        client.subscriptions.active_trade_subs.insert(sibling_id);
        client
            .subscriptions
            .book_sync
            .request_recovery_if_subscribed(
                &client.subscriptions.active_delta_subs,
                sibling_id,
                Instant::now(),
            );
        client
            .subscriptions
            .order_books
            .insert(sibling_id, OrderBook::new(sibling_id, BookType::L2_MBP));
        client.subscriptions.last_quotes.insert(
            sibling_id,
            QuoteTick::new(
                sibling_id,
                Price::from("0.49"),
                Price::from("0.51"),
                Quantity::from("1"),
                Quantity::from("1"),
                UnixNanos::default(),
                UnixNanos::default(),
            ),
        );

        let requested_id = fixture_yes_instrument_id();
        client
            .subscribe_quotes(SubscribeQuotes::new(
                requested_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("missing sibling subscription should queue auto-load");
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() >= 2 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        client
            .subscriptions
            .pending_auto_loads
            .lock()
            .insert(sibling_id);

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&requested_id)
                        && !client.subscriptions.active_quote_subs.contains(&sibling_id)
                        && !client.instruments.load().contains_key(&sibling_id)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(!client.subscriptions.active_quote_subs.contains(&sibling_id));
        assert!(!client.subscriptions.active_delta_subs.contains(&sibling_id));
        assert!(!client.subscriptions.active_trade_subs.contains(&sibling_id));
        assert!(!client.instruments.load().contains_key(&sibling_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_NO))
        );
        assert!(!client.subscriptions.order_books.contains_key(&sibling_id));
        assert!(!client.subscriptions.last_quotes.contains_key(&sibling_id));
        assert!(!client.subscriptions.book_sync.book_gated(sibling_id));
        assert!(
            !client
                .subscriptions
                .pending_auto_loads
                .lock()
                .contains(&sibling_id)
        );
        assert!(
            !client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TEST_TOKEN_ID_NO))
        );

        let query_count = state.queries.lock().len();
        let payload_count = state.market_payloads.lock().await.len();

        for instrument_id in [requested_id, sibling_id] {
            let _ = client.subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ));
        }

        // Quiet period: terminal resubscriptions must not enqueue a later auto-load or WS payload.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(state.queries.lock().len(), query_count,);
        assert_eq!(state.market_payloads.lock().await.len(), payload_count);
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&requested_id)
        );
        assert!(!client.subscriptions.active_quote_subs.contains(&sibling_id));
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
    async fn auto_load_normal_response_explicit_closed_is_terminal() {
        let filter_calls = Arc::new(AtomicUsize::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        let filter_calls_clone = filter_calls.clone();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "count-calls",
            move |_| {
                filter_calls_clone.fetch_add(1, Ordering::SeqCst);
                true
            },
        )));

        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 3;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;

        let instrument_id = fixture_yes_instrument_id();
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
            .expect("missing closed instrument subscription should queue auto-load");

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&instrument_id)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            state.queries.lock().as_slice(),
            &[ExpiredAutoLoadQuery {
                condition_ids: Some(TEST_CONDITION_ID.to_string()),
                closed: None,
            }],
        );
        assert_eq!(filter_calls.load(Ordering::SeqCst), 0);
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(state.market_payloads.lock().await.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_filtered_closed_resolution_subscription_clears_intent() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "reject-all",
            |_| false,
        )));
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("status subscription should queue auto-load");
        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            !client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
    }

    #[rstest]
    #[case::no_retry_budget(0)]
    #[case::retries_available(2)]
    #[tokio::test]
    async fn auto_load_filtered_quote_subscription_stops_without_error(#[case] max_retries: u32) {
        if super::super::test_logging::run_in_isolated_process() {
            return;
        }

        let _capture = super::super::test_logging::capture_logs().await;

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_recheck_fixture_value()
            ]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "reject-all",
            |_| false,
        )));
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = max_retries;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("quote subscription should queue auto-load");
        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let logs = super::super::test_logging::messages();
        assert_eq!(
            state.queries.lock().as_slice(),
            &[ExpiredAutoLoadQuery {
                condition_ids: Some(TEST_CONDITION_ID.to_string()),
                closed: None,
            }],
        );
        assert!(logs.iter().any(|(level, message)| {
            *level == log::Level::Debug
                && message == &format!("Auto-loaded instrument {instrument_id} filtered out")
        }));
        assert!(
            !logs.iter().any(|(level, _)| *level == log::Level::Error),
            "Unexpected ERROR logs: {logs:?}",
        );
        assert!(!client.subscriptions.has_intent(instrument_id));
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(client.subscriptions.pending_auto_loads.lock().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(state.market_payloads.lock().await.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[case::cached_sibling(false, false)]
    #[case::cached_during_load(true, false)]
    #[case::cached_during_cleanup(true, true)]
    #[tokio::test]
    async fn auto_load_filter_rejection_preserves_explicitly_loaded_sibling(
        #[case] load_in_flight: bool,
        #[case] cleanup_in_progress: bool,
    ) {
        let market = gamma_market_recheck_fixture_value();

        let reply_release = Arc::new(tokio::sync::Semaphore::new(0));
        let first_reply = if load_in_flight {
            ScriptedAutoLoadReply::gated(serde_json::json!([market.clone()]), reply_release.clone())
        } else {
            ScriptedAutoLoadReply::ok(serde_json::json!([market.clone()]))
        };

        let state = ScriptedAutoLoadServerState::new(
            vec![
                first_reply,
                ScriptedAutoLoadReply::ok(serde_json::json!([market])),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        let sibling_id = fixture_no_instrument_id();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "reject-no",
            move |instrument| instrument.id() != sibling_id,
        )));
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let reconcile_mutex = client.subscriptions.ws_sub_mutex.clone();
        let reconcile_guard = if cleanup_in_progress {
            Some(reconcile_mutex.lock().await)
        } else {
            None
        };

        if load_in_flight {
            client
                .subscribe_quotes(SubscribeQuotes::new(
                    sibling_id,
                    Some(client.client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("missing sibling subscription should auto-load");
            wait_until_async(
                || {
                    let state = state.clone();
                    async move { state.queries.lock().len() == 1 }
                },
                StdDuration::from_secs(3),
            )
            .await;
        }

        if cleanup_in_progress {
            reply_release.add_permits(1);
            wait_until_async(
                || {
                    let client = &client;
                    async move { !client.subscriptions.active_quote_subs.contains(&sibling_id) }
                },
                StdDuration::from_secs(3),
            )
            .await;
        }

        client
            .request_instrument(RequestInstrument::new(
                sibling_id,
                None,
                None,
                Some(client.client_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .expect("explicit sibling request should bypass filters");
        wait_until_async(
            || {
                let client = &client;
                async move { client.instruments.contains_key(&sibling_id) }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let sibling = client
            .instruments
            .get_cloned(&sibling_id)
            .expect("cached sibling");
        client
            .subscribe_quotes(SubscribeQuotes::new(
                sibling_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("cached sibling subscription");
        drop(reconcile_guard);
        wait_until_async(
            || {
                let client = &client;
                async move {
                    client
                        .subscriptions
                        .ws_open_tokens
                        .contains(&Ustr::from(TEST_TOKEN_ID_NO))
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        if load_in_flight {
            reply_release.add_permits(1);
        } else {
            client
                .subscribe_quotes(SubscribeQuotes::new(
                    fixture_yes_instrument_id(),
                    Some(client.client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("Yes subscription should auto-load");
        }

        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(client.instruments.get_cloned(&sibling_id), Some(sibling));
        assert!(client.subscriptions.active_quote_subs.contains(&sibling_id));
        assert!(
            client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TEST_TOKEN_ID_NO))
        );
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_NO))
        );
        assert!(
            client
                .instruments
                .contains_key(&fixture_yes_instrument_id())
        );
        assert_eq!(state.queries.lock().len(), 2);
        client.disconnect().await.expect("disconnect data client");
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_filtered_open_resolution_subscription_clears_intent(
        #[values(false, true)] superseded: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let payload = serde_json::json!([market.clone()]);
        let reply = if superseded {
            ScriptedAutoLoadReply::gated(payload, release.clone())
        } else {
            ScriptedAutoLoadReply::ok(payload)
        };

        let state = ScriptedAutoLoadServerState::new(vec![reply], vec![]);
        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        let expiry = "2099-12-01T00:00:00Z".parse().unwrap();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "reject-current",
            move |instrument| superseded && instrument.expiration_ns() != Some(expiry),
        )));
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("status subscription should queue auto-load");

        if superseded {
            wait_until_async(
                || async { !state.queries.lock().is_empty() },
                StdDuration::from_secs(3),
            )
            .await;
            market["endDate"] = serde_json::json!("2099-12-01T00:00:00Z");
            let current =
                parse_markets_with_transient(&[from_value(market).unwrap()], UnixNanos::from(25)).0;
            let instrument = current
                .iter()
                .find(|instrument| instrument.id() == instrument_id)
                .unwrap();
            cache_instrument_unchecked(
                &client.instruments,
                &client.subscriptions.token_meta,
                instrument,
            );
            release.add_permits(1);
        }

        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            !client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
        assert_eq!(
            client
                .instruments
                .get_cloned(&instrument_id)
                .and_then(|instrument| instrument.expiration_ns()),
            superseded.then_some(expiry),
        );
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_positive_closed_probe_retains_resolution_watch() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("missing closed instrument status subscription should queue auto-load");
        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            state.queries.lock().as_slice(),
            &[
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
            ],
        );
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(
            client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );

        let ws_ctx = make_client_ws_ctx(&client);
        handle_market_message(
            make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
            &ws_ctx,
        );

        let status = tokio::time::timeout(StdDuration::from_secs(2), async {
            loop {
                match data_rx.recv().await {
                    Some(DataEvent::Data(NautilusData::InstrumentStatus(status)))
                        if status.instrument_id == instrument_id =>
                    {
                        return status;
                    }
                    Some(_) => {}
                    None => panic!("data event channel closed before resolution status"),
                }
            }
        })
        .await
        .expect("timed out waiting for resolution status");

        assert_eq!(status.instrument_id, instrument_id);
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_closed_resolution_subscription_waits_for_strict_outcome() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("missing closed instrument status subscription should queue auto-load");

        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(
            client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
        wait_until_async(
            || {
                let state = state.clone();
                async move { !state.market_payloads.lock().await.is_empty() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TEST_TOKEN_ID_YES))
        );

        let ws_ctx = make_client_ws_ctx(&client);
        handle_market_message(
            make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
            &ws_ctx,
        );

        let status = tokio::time::timeout(StdDuration::from_secs(2), async {
            loop {
                match data_rx.recv().await {
                    Some(DataEvent::Data(NautilusData::InstrumentStatus(status)))
                        if status.instrument_id == instrument_id =>
                    {
                        return status;
                    }
                    Some(_) => {}
                    None => panic!("data event channel closed before resolution status"),
                }
            }
        })
        .await
        .expect("timed out waiting for resolution status");

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_instrument_status_subs
                        .contains(&instrument_id)
                }
            },
            StdDuration::from_secs(2),
        )
        .await;

        assert_eq!(status.instrument_id, instrument_id);
        assert!(
            !client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_applies_between_transient_auto_load_attempts() {
        let reply_release = Arc::new(tokio::sync::Semaphore::new(0));
        let market = gamma_market_recheck_fixture_value();
        let mut transient = gamma_market_future_closed_fixture_value();
        transient["clobTokenIds"] = Value::String("[]".to_string());
        let transient_reply = ScriptedAutoLoadReply::ok(serde_json::json!([transient]));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                transient_reply.clone(),
                ScriptedAutoLoadReply::gated(
                    serde_json::json!([market.clone()]),
                    reply_release.clone(),
                ),
            ],
            vec![transient_reply],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 1;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;
        let instruments = instruments_from_gamma_fixture(market);
        let sibling = instruments
            .iter()
            .find(|instrument| instrument.id() == fixture_no_instrument_id())
            .expect("No sibling instrument")
            .clone();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &sibling,
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &sibling,
            PositionId::new("P-PENDING-SIBLING"),
        );
        let instrument_id = fixture_yes_instrument_id();
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("status subscription should queue auto-load");
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() == 3 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 2);
        assert!(
            !client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );

        let ws_ctx = make_client_ws_ctx(&client);
        handle_market_message(
            make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
            &ws_ctx,
        );

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
            count_instrument_close_events(events) == 1
        })
        .await;

        wait_until_async(
            || {
                let client = &client;
                async move { !client.pending_resolutions.contains_key(TEST_CONDITION_ID) }
            },
            StdDuration::from_secs(2),
        )
        .await;

        assert!(
            matches!(events.as_slice(), [DataEvent::Data(NautilusData::InstrumentStatus(status)), DataEvent::Data(NautilusData::InstrumentClose(close))]
            if status.instrument_id == sibling.id() && close.instrument_id == sibling.id()
                && close.close_price.as_decimal() == rust_decimal::Decimal::ZERO)
        );
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );

        reply_release.add_permits(1);
        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(2),
        )
        .await;

        let events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();
        assert!(
            matches!(events.as_slice(), [DataEvent::Data(NautilusData::Instrument(_)), DataEvent::Data(NautilusData::InstrumentStatus(status))]
            if status.instrument_id == instrument_id && status.action == MarketStatusAction::Close)
        );
        assert!(
            !client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(client.deferred_resolutions.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_resolution_watch_insert_rechecks_intent_under_owner_lock() {
        let reply_release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([gamma_market_recheck_fixture_value()]),
                reply_release.clone(),
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("status subscription should queue auto-load");
        wait_until_async(
            || {
                let state = state.clone();
                async move { !state.queries.lock().is_empty() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let owner_lock = client.resolve_watch_apply_mutex.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel(1);
        let (unlock_tx, unlock_rx) = std::sync::mpsc::sync_channel(1);

        let lock_thread = std::thread::spawn(move || {
            let _guard = owner_lock.lock();
            locked_tx.send(()).expect("report owner lock acquired");
            unlock_rx.recv().expect("wait to release owner lock");
        });

        locked_rx
            .recv_timeout(StdDuration::from_secs(1))
            .expect("owner lock should be acquired");

        reply_release.add_permits(1);
        wait_until_async(
            || {
                let client = &client;
                async move { client.instruments.load().contains_key(&instrument_id) }
            },
            StdDuration::from_secs(3),
        )
        .await;

        client
            .subscriptions
            .active_instrument_status_subs
            .remove(&instrument_id);
        unlock_tx.send(()).expect("release owner lock");
        lock_thread.join().expect("owner lock thread");
        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
    }

    #[rstest]
    #[case::open(false, false)]
    #[case::closed(true, false)]
    #[case::resolved(true, true)]
    #[tokio::test]
    async fn reset_isolates_auto_load_completion_after_filter(
        #[case] closed: bool,
        #[case] resolved: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["closed"] = Value::Bool(closed);
        if resolved {
            market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        }

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_max_retries = 0;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new((Mutex::new(false), parking_lot::Condvar::new()));
        let filter_entered = entered.clone();
        let filter_release = release.clone();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "reset-during-filter",
            move |_| {
                filter_entered.notify_one();
                let (lock, condition) = &*filter_release;
                let mut released = lock.lock();
                while !*released {
                    condition.wait(&mut released);
                }

                true
            },
        )));

        subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
        tokio::time::timeout(StdDuration::from_secs(3), entered.notified())
            .await
            .expect("auto-load entered the filter");

        client.reset_client();
        let (lock, condition) = &*release;
        *lock.lock() = true;
        condition.notify_all();
        client.disconnect_client().await.expect("old tasks drained");

        assert!(client.instruments.is_empty());
        assert!(client.subscriptions.token_meta.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.pending_resolutions.is_empty());
        assert!(client.subscriptions.closed_condition_ids.lock().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn reset_rejects_old_resolution_context() {
        let state = ScriptedAutoLoadServerState::new(vec![], vec![]);
        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );
        subscribe_test_resolution(&mut client, instrument.id());
        let old_ctx = client.resolution_context();

        client.reset_client();
        let result =
            apply_condition_resolution(&old_ctx, TEST_CONDITION_ID, TEST_TOKEN_ID_YES, "Yes").await;

        assert_eq!(result, ResolveApplyResult::Ignored);
        assert!(old_ctx.pending_resolutions.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.closed_condition_ids.lock().is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    fn reset_rejects_old_instrument_publication() {
        let mut client = make_local_test_client();
        let old_ctx = make_client_ws_ctx(&client);
        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        let mut published = false;

        client.reset_client();
        let applied = apply_live_instrument(
            &old_ctx.subscriptions.closed_condition_ids,
            &old_ctx.instrument_update_state.lock(),
            &old_ctx.instruments,
            &old_ctx.subscriptions.token_meta,
            true,
            &instrument,
            |_| published = true,
        );

        assert!(!applied);
        assert!(!published);
        assert!(old_ctx.instruments.is_empty());
        assert!(client.instruments.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn reset_isolates_delayed_auto_load_generation() {
        let old_reply_release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::gated(
                    serde_json::json!([gamma_market_future_closed_fixture_value()]),
                    old_reply_release.clone(),
                ),
                ScriptedAutoLoadReply::ok(serde_json::json!(
                    [gamma_market_recheck_fixture_value()]
                )),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let instrument_id = fixture_yes_instrument_id();

        let subscribe = |client: &mut PolymarketDataClient| {
            client.subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
        };

        subscribe(&mut client).expect("old-generation subscription");
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() == 1 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.reset_client();
        client
            .await_tasks_with_timeout(Duration::from_secs(1))
            .await
            .expect("old auto-load generation drained");
        client
            .tasks
            .start_generation()
            .expect("new auto-load generation");
        client.cancellation_token = client.tasks.cancellation_token();
        subscribe(&mut client).expect("new-generation subscription");
        wait_until_async(
            || {
                let client = &client;
                let state = state.clone();
                async move {
                    state.queries.lock().len() == 2
                        && client.instruments.load().contains_key(&instrument_id)
                        && client
                            .subscriptions
                            .active_quote_subs
                            .contains(&instrument_id)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        while data_rx.try_recv().is_ok() {}

        old_reply_release.add_permits(1);
        // Quiet period: cancellation may drop the old HTTP request before the gated server handler
        // completes, and the detached task has no completion handle. Allow any stale mutation or
        // publication to become observable before asserting isolation.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(
            !client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(
            !client
                .subscriptions
                .pending_auto_loads
                .lock()
                .contains(&instrument_id)
        );
        assert!(data_rx.try_recv().is_err());
        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 1);
        assert_eq!(state.queries.lock().len(), 2,);
    }

    #[rstest]
    #[tokio::test]
    async fn reset_isolates_closed_application_after_http_completion() {
        let reply_release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([gamma_market_future_closed_fixture_value()]),
                reply_release.clone(),
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let instrument_id = fixture_yes_instrument_id();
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
            .expect("old-generation subscription");
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() == 1 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let old_pending = client.subscriptions.pending_auto_loads.clone();
        let (pending_locked_tx, pending_locked_rx) = std::sync::mpsc::sync_channel(1);
        let (pending_release_tx, pending_release_rx) = std::sync::mpsc::sync_channel(1);

        let pending_lock_thread = std::thread::spawn(move || {
            let _guard = old_pending.lock();
            pending_locked_tx
                .send(())
                .expect("signal pending auto-load gate");
            pending_release_rx
                .recv()
                .expect("release pending auto-load gate");
        });

        pending_locked_rx
            .recv_timeout(StdDuration::from_secs(3))
            .expect("pending auto-load gate");
        let old_closed_condition_ids = client.subscriptions.closed_condition_ids.clone();
        reply_release.add_permits(1);
        wait_until_async(
            || {
                let closed_condition_ids = old_closed_condition_ids.clone();
                async move { closed_condition_ids.lock().contains(TEST_CONDITION_ID) }
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.reset_client();
        let new_instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &new_instrument,
        );
        client.subscriptions.active_quote_subs.insert(instrument_id);
        pending_release_tx
            .send(())
            .expect("release pending auto-load gate");
        pending_lock_thread
            .join()
            .expect("pending auto-load gate thread");
        // Quiet period: the detached old-generation task has no completion handle. Give its
        // cancellation branch time to run before checking that no old cache mutation crossed reset.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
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
    #[case::transient("[]")]
    #[case::malformed("not-json")]
    #[tokio::test]
    async fn auto_load_unusable_closed_market_skips_hydration_retry(#[case] token_ids: &str) {
        let mut closed_unusable = gamma_market_future_closed_fixture_value();
        closed_unusable["clobTokenIds"] = Value::String(token_ids.to_string());

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                closed_unusable.clone()
            ]))],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                closed_unusable
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 2;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;

        let instrument_id = fixture_yes_instrument_id();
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
            .expect("unusable closed market subscription should queue auto-load");

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&instrument_id)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            state.queries.lock().as_slice(),
            &[
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
            ],
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(state.market_payloads.lock().await.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[case::status(true, false)]
    #[case::close(false, true)]
    #[case::both(true, true)]
    #[tokio::test]
    async fn auto_load_applies_fetched_resolution_without_polling(
        #[case] status_intent: bool,
        #[case] close_intent: bool,
        #[values(false, true)] positive_probe: bool,
        #[values("future", "stale", "missing")] expiration: &str,
    ) {
        let mut market = if expiration == "stale" {
            gamma_market_expired_fixture_value()
        } else {
            gamma_market_future_closed_fixture_value()
        };

        market["closed"] = Value::Bool(true);
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());

        if expiration == "missing" {
            for key in ["endDate", "endDateIso"] {
                market[key] = Value::Null;
            }

            market["events"] = serde_json::json!([]);
        }

        let reply = ScriptedAutoLoadReply::ok(serde_json::json!([market]));

        let state = if positive_probe {
            ScriptedAutoLoadServerState::new(
                vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
                vec![reply],
            )
        } else {
            ScriptedAutoLoadServerState::new(vec![reply], vec![])
        };

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_max_retries = 0;

        let instrument_ids = [
            fixture_yes_instrument_id(),
            fixture_instrument_id(TEST_CONDITION_ID, TEST_TOKEN_ID_NO),
        ];

        for instrument_id in instrument_ids {
            if status_intent {
                client
                    .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                        instrument_id,
                        Some(client.client_id),
                        None,
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                    ))
                    .unwrap();
            }

            if close_intent {
                client
                    .subscribe_instrument_close(SubscribeInstrumentClose::new(
                        instrument_id,
                        Some(client.client_id),
                        None,
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                    ))
                    .unwrap();
            }
        }

        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(5),
        )
        .await;

        assert_eq!(
            apply_condition_resolution(
                &client.resolution_context(),
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                "Yes"
            )
            .await,
            ResolveApplyResult::Ignored,
        );
        let ws_ctx = make_client_ws_ctx(&client);
        handle_market_message(
            make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
            &ws_ctx,
        );

        let mut statuses = Vec::new();
        let mut closes = Vec::new();

        while let Ok(event) = data_rx.try_recv() {
            match event {
                DataEvent::Data(NautilusData::InstrumentStatus(status)) => statuses.push(status),
                DataEvent::Data(NautilusData::InstrumentClose(close)) => closes.push(close),
                _ => {}
            }
        }

        assert_eq!(statuses.len(), usize::from(status_intent) * 2);
        assert_eq!(closes.len(), usize::from(close_intent) * 2);

        if status_intent {
            assert_eq!(
                statuses
                    .iter()
                    .map(|status| status.instrument_id)
                    .collect::<AHashSet<_>>(),
                AHashSet::from_iter(instrument_ids)
            );
        }

        if close_intent {
            assert_eq!(
                closes
                    .iter()
                    .map(|close| close.instrument_id)
                    .collect::<AHashSet<_>>(),
                AHashSet::from_iter(instrument_ids)
            );
        }

        for status in statuses {
            assert!(instrument_ids.contains(&status.instrument_id));
            assert_eq!(status.action, MarketStatusAction::Close);
        }

        for close in closes {
            let expected = if close.instrument_id == instrument_ids[0] {
                rust_decimal::Decimal::ONE
            } else {
                rust_decimal::Decimal::ZERO
            };

            assert_eq!(close.close_price.as_decimal(), expected);
            assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
        }

        assert_eq!(
            state.queries.lock().len(),
            if positive_probe { 2 } else { 1 }
        );
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[tokio::test]
    async fn default_resolution_subscription_does_not_open_websocket() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_recheck_fixture_value()
            ]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                fixture_yes_instrument_id(),
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();

        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(5),
        )
        .await;

        assert!(
            client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(state.market_payloads.lock().await.is_empty());
    }

    #[rstest]
    #[case::status(true, false)]
    #[case::close(false, true)]
    #[case::both(true, true)]
    #[tokio::test]
    async fn cached_expired_resolution_subscription_preserves_deadline_and_delivery(
        #[case] status_intent: bool,
        #[case] close_intent: bool,
        #[values(false, true)] timed_out: bool,
        #[values(None, Some(true))] reported_closed: Option<bool>,
    ) {
        let mut market = gamma_market_future_closed_fixture_value();
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());

        let state = ScriptedAutoLoadServerState::new(
            vec![],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                market.clone()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.resolve_poll_enabled = true;
        client.config.resolve_poll_grace_secs = 0;
        client.config.resolve_poll_max_wait_secs = 300;
        let mut instrument = instrument_from_gamma_fixture(market);

        let expiration = if timed_out {
            UnixNanos::from(1)
        } else {
            UnixNanos::from(client.clock.get_time_ns().as_u64() - 1_000_000_000)
        };

        if let InstrumentAny::BinaryOption(binary) = &mut instrument {
            binary.expiration_ns = expiration;
            if let Some(closed) = reported_closed {
                crate::filters::set_market_closed(binary, closed);
            }
        }

        let instrument_id = instrument.id();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );

        if status_intent {
            client
                .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                    instrument_id,
                    Some(client.client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("expired metadata still supports a status owner");
        }

        if close_intent {
            client
                .subscribe_instrument_close(SubscribeInstrumentClose::new(
                    instrument_id,
                    Some(client.client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("expired metadata still supports a close owner");
        }

        assert_eq!(
            client
                .resolve_poll_watchlist
                .read()
                .get(&TEST_CONDITION_ID.to_string())
                .unwrap()
                .expiration_ns,
            expiration
        );
        assert!(
            client
                .subscribe_quotes(SubscribeQuotes::new(
                    instrument_id,
                    Some(client.client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .is_err()
        );
        client.register_resolve_poll_task().unwrap();

        if timed_out {
            wait_until_async(
                || async {
                    client
                        .resolve_poll_watchlist
                        .read()
                        .get(&TEST_CONDITION_ID.to_string())
                        .is_some_and(|entry| entry.paused)
                },
                StdDuration::from_secs(3),
            )
            .await;

            assert_eq!(
                client
                    .resolve_poll_watchlist
                    .read()
                    .get(&TEST_CONDITION_ID.to_string())
                    .unwrap()
                    .expiration_ns,
                expiration
            );
            assert!(data_rx.try_recv().is_err());
            client
                .request_data(RequestCustomData::new(
                    client.client_id,
                    DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
                    None,
                    None,
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
        }

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
            if timed_out {
                events.iter().any(is_resolve_response)
            } else {
                events
                    .iter()
                    .filter(|event| {
                        matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_)))
                    })
                    .count()
                    == usize::from(status_intent)
                    && count_instrument_close_events(events) == usize::from(close_intent)
            }
        })
        .await;

        client.stop_client();
        client
            .await_tasks_with_timeout(StdDuration::from_secs(2))
            .await
            .unwrap();

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            usize::from(status_intent)
        );
        assert_eq!(
            count_instrument_close_events(&events),
            usize::from(close_intent)
        );
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[rstest]
    #[case::gamma(false)]
    #[case::clob(true)]
    #[tokio::test]
    async fn data_only_resolution_delivers_with_default_discovery_disabled(
        #[case] clob_fallback: bool,
    ) {
        let state = TestServerState::default();
        *state.gamma_response.lock().await =
            Some(serde_json::json!([gamma_market_recheck_fixture_value()]));
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.resolve_poll_enabled = true;
        client.config.resolve_poll_interval_secs = 1;
        client.config.resolve_poll_grace_secs = 0;
        client.config.resolve_poll_max_wait_secs = 300;
        client.connect().await.unwrap();
        assert_eq!(client.ws_client.connection_count(), 0);

        let instrument_ids = [
            fixture_yes_instrument_id(),
            fixture_instrument_id(TEST_CONDITION_ID, TEST_TOKEN_ID_NO),
        ];

        for instrument_id in instrument_ids {
            subscribe_test_resolution(&mut client, instrument_id);
        }

        wait_until_async(
            || async {
                client
                    .resolve_poll_watchlist
                    .read()
                    .get(&TEST_CONDITION_ID.to_string())
                    .is_some_and(|entry| entry.tracked.len() == 2)
            },
            StdDuration::from_secs(3),
        )
        .await;

        let mut market = gamma_market_future_closed_fixture_value();

        if clob_fallback {
            state.clob_market_by_condition.lock().await.insert(
                TEST_CONDITION_ID.to_string(),
                make_clob_market_value(
                    TEST_CONDITION_ID,
                    TEST_TOKEN_ID_YES,
                    TEST_TOKEN_ID_NO,
                    true,
                ),
            );
        } else {
            market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        }

        *state.gamma_response.lock().await = Some(serde_json::json!([market]));

        {
            let mut entries = client.resolve_poll_watchlist.write();
            let entry = entries.get_mut(TEST_CONDITION_ID).unwrap();
            entry.expiration_ns =
                UnixNanos::from(client.clock.get_time_ns().as_u64() - 1_000_000_000);
            assert!(
                entry
                    .tracked
                    .values()
                    .all(|tracked| tracked.open_position_ids.is_empty())
            );
        }

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(5), |events| {
            count_instrument_close_events(events) == 2
        })
        .await;

        client.disconnect().await.unwrap();

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            2
        );
        assert_eq!(count_instrument_close_events(&events), 2);

        for event in events {
            if let DataEvent::Data(NautilusData::InstrumentClose(close)) = event {
                assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
                assert_eq!(
                    close.close_price.as_decimal(),
                    if close.instrument_id == instrument_ids[0] {
                        rust_decimal::Decimal::ONE
                    } else {
                        rust_decimal::Decimal::ZERO
                    }
                );
            }
        }

        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(state.market_payloads.lock().await.is_empty());
    }

    fn subscribe_test_resolution(client: &mut PolymarketDataClient, instrument_id: InstrumentId) {
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        client
            .subscribe_instrument_close(SubscribeInstrumentClose::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn v2_resolution_queries_closed_markets_when_open_query_is_empty(
        #[values(false, true)] closed: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!("v2");
        market["positionIds"] = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        market["clobTokenIds"] = serde_json::json!("[\"101\",\"202\"]");
        market["resolutionStatus"] = serde_json::json!("resolved");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        market["closed"] = serde_json::json!(closed);

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(if closed {
                serde_json::json!([])
            } else {
                serde_json::json!([market.clone()])
            })],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                market.clone()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let instrument = instrument_from_gamma_fixture(market);
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );
        client
            .subscriptions
            .active_instrument_close_subs
            .insert(instrument.id());
        upsert_data_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &instrument,
        );

        let stats = fetch_and_apply_resolutions_by_condition_ids(
            client.provider.http_client(),
            &client.clob_public_client,
            &client.resolution_context(),
            &[TEST_CONDITION_ID.into()],
            ResolveBatchErrorMode::Continue,
            true,
            true,
        )
        .await;

        assert_eq!(stats.fetched_markets, 1);
        assert_eq!(stats.resolved_markets, 1);
        assert_eq!(stats.clob_fallback_successes, 0);
        assert!(stats.failed_condition_ids.is_empty());
        assert_eq!(
            stats.emitted_condition_ids,
            vec![TEST_CONDITION_ID.to_string()]
        );

        let DataEvent::Data(NautilusData::InstrumentClose(close)) = data_rx.try_recv().unwrap()
        else {
            panic!("expected close")
        };

        assert_eq!(close.instrument_id, instrument.id());
        assert_eq!(close.close_price, Price::from("1.000"));
        assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
        assert!(data_rx.try_recv().is_err());
        assert_eq!(
            *state.queries.lock(),
            if closed {
                vec![
                    ExpiredAutoLoadQuery {
                        condition_ids: Some(TEST_CONDITION_ID.into()),
                        closed: None,
                    },
                    ExpiredAutoLoadQuery {
                        condition_ids: Some(TEST_CONDITION_ID.into()),
                        closed: Some("true".into()),
                    },
                ]
            } else {
                vec![ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.into()),
                    closed: None,
                }]
            }
        );
    }

    struct ResolutionPublicationGate {
        channels: Mutex<Option<(SyncSender<()>, Receiver<()>)>>,
    }

    impl Wake for ResolutionPublicationGate {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            if let Some((entered, release)) = self.channels.lock().take() {
                entered.send(()).expect("publication reached");
                release.recv().expect("publication released");
            }
        }
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolution_serializes_mapping_validation_and_publication() {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!("v2");
        let ids: Vec<String> = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        market["positionIds"] = serde_json::json!(ids);
        market["resolutionStatus"] = serde_json::json!("resolved");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        let original = instrument_from_gamma_fixture(market.clone());
        let mut outcomes: Vec<String> = from_str(market["outcomes"].as_str().unwrap()).unwrap();
        outcomes.swap(0, 1);
        market["outcomes"] = serde_json::json!(to_string(&outcomes).unwrap());
        let replacement = instrument_from_gamma_fixture(market);
        let (ctx, mut data_rx) = make_ws_ctx();
        cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &original);
        ctx.subscriptions
            .active_instrument_status_subs
            .insert(original.id());
        ctx.subscriptions
            .active_instrument_close_subs
            .insert(original.id());
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &original);

        let evidence = StrictResolvedMarket {
            market_version: "v2".into(),
            condition_id: TEST_CONDITION_ID.into(),
            asset_ids: ids.clone(),
            outcomes: vec![outcomes[1].clone(), outcomes[0].clone()],
            winning_asset_id: ids[0].clone(),
            winning_outcome: outcomes[1].clone(),
        };

        let (entered_tx, entered_rx) = sync_channel(0);
        let (release_tx, release_rx) = sync_channel(0);

        let waker = Waker::from(Arc::new(ResolutionPublicationGate {
            channels: Mutex::new(Some((entered_tx, release_rx))),
        }));

        assert!(
            data_rx
                .poll_recv(&mut Context::from_waker(&waker))
                .is_pending()
        );
        let resolve_ctx = ctx.resolve_context();

        let resolution = spawn_async(async move {
            apply_condition_resolution_with_assets(
                &resolve_ctx,
                &evidence.condition_id,
                &evidence.winning_asset_id,
                &evidence.winning_outcome,
                &evidence.asset_ids,
                "v2",
                Some(&evidence),
            )
            .await
        });

        entered_rx
            .recv_timeout(StdDuration::from_secs(5))
            .expect("status publication");
        let terminal_locked = ctx.subscriptions.closed_condition_ids.try_lock().is_none();
        let closed = ctx.subscriptions.closed_condition_ids.clone();
        let instruments = ctx.instruments.clone();
        let update_state = ctx.instrument_update_state.clone();
        let token_meta = ctx.subscriptions.token_meta.clone();
        let data_sender = ctx.data_sender.clone();

        let refresh = spawn(move || {
            apply_live_instrument(
                &closed,
                &update_state.lock(),
                &instruments,
                &token_meta,
                true,
                &replacement,
                |instrument| {
                    data_sender
                        .send(DataEvent::Data(instrument.unwrap().clone().into()))
                        .unwrap();
                },
            )
        });

        release_tx.send(()).expect("release publication");
        let applied = resolution.await.unwrap();
        let refreshed = refresh.join().unwrap();
        let events = from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        assert!(terminal_locked);
        assert_eq!(applied, ResolveApplyResult::Applied { emitted_closes: 1 });
        assert!(!refreshed);
        assert_eq!(
            ctx.instruments.get_cloned(&original.id()),
            Some(original.clone())
        );
        assert_eq!(events.len(), 2);

        let DataEvent::Data(NautilusData::InstrumentStatus(status)) = &events[0] else {
            panic!("expected status");
        };

        assert_eq!(status.instrument_id, original.id());
        assert_eq!(status.action, MarketStatusAction::Close);

        let DataEvent::Data(NautilusData::InstrumentClose(close)) = &events[1] else {
            panic!("expected close");
        };

        assert_eq!(close.instrument_id, original.id());
        assert_eq!(close.close_price, Price::from("1.000"));
        assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
    }

    #[rstest]
    #[case::initial_failure(true)]
    #[case::closed_followup_failure(false)]
    #[tokio::test]
    async fn v2_resolution_reports_gamma_failures_without_discarding_partial_results(
        #[case] initial_failure: bool,
        #[values(
            ResolveBatchErrorMode::Continue,
            ResolveBatchErrorMode::StopOnFirstError
        )]
        error_mode: ResolveBatchErrorMode,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!("v2");
        market["positionIds"] = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        market["resolutionStatus"] = serde_json::json!("resolved");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");

        let attempts = usize::try_from(RetryConfig::default().max_retries).unwrap() + 1;

        let open_replies = if initial_failure {
            vec![ScriptedAutoLoadReply::failed(); attempts]
        } else {
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                market.clone()
            ]))]
        };

        let state = ScriptedAutoLoadServerState::new(
            open_replies,
            vec![ScriptedAutoLoadReply::failed(); attempts],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);

        for condition_id in [TEST_CONDITION_ID, "0xMISSING"] {
            let mut owned = market.clone();
            owned["conditionId"] = serde_json::json!(condition_id);
            let instrument = instrument_from_gamma_fixture(owned);
            cache_instrument_unchecked(
                &client.instruments,
                &client.subscriptions.token_meta,
                &instrument,
            );
            client
                .subscriptions
                .active_instrument_close_subs
                .insert(instrument.id());
            upsert_data_resolve_watch_entry_from_instrument(
                &client.resolve_poll_watchlist,
                &instrument,
            );
        }

        let stats = fetch_and_apply_resolutions_by_condition_ids(
            client.provider.http_client(),
            &client.clob_public_client,
            &client.resolution_context(),
            &[TEST_CONDITION_ID.into(), "0xMISSING".into()],
            error_mode,
            true,
            true,
        )
        .await;
        let events = from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        let mut failed = if initial_failure {
            vec![TEST_CONDITION_ID.to_string(), "0xMISSING".into()]
        } else {
            vec!["0xMISSING".into()]
        };

        failed.sort();

        assert_eq!(stats.failed_condition_ids, failed);
        assert!(stats.error.as_ref().unwrap().contains("500"));
        assert_eq!(stats.fetched_markets, usize::from(!initial_failure));
        assert_eq!(stats.resolved_markets, usize::from(!initial_failure));
        assert_eq!(stats.clob_fallback_successes, 0);
        assert_eq!(
            stats.emitted_condition_ids,
            if initial_failure {
                vec![]
            } else {
                vec![TEST_CONDITION_ID.to_string()]
            }
        );
        assert_eq!(
            count_instrument_close_events(&events),
            usize::from(!initial_failure)
        );
        assert_eq!(
            state.queries.lock().len(),
            if initial_failure {
                attempts
            } else {
                attempts + 1
            }
        );
    }

    #[rstest]
    #[case::indexing_lag(false, true)]
    #[case::transport_failure(true, true)]
    #[case::exhausted(false, false)]
    #[tokio::test]
    async fn websocket_resolution_retries_gamma_until_final(
        #[case] transport_failure: bool,
        #[case] final_metadata: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!("v2");
        let ids: Vec<String> = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        let outcomes: Vec<String> = from_str(market["outcomes"].as_str().unwrap()).unwrap();
        market["positionIds"] = serde_json::json!(ids);
        market["resolutionStatus"] = serde_json::json!("resolved");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        let instrument = instrument_from_gamma_fixture(market.clone());
        let mut pending = market.clone();
        pending["resolutionStatus"] = serde_json::json!("active");

        let initial_reply = if transport_failure {
            ScriptedAutoLoadReply::failed()
        } else {
            ScriptedAutoLoadReply::ok(serde_json::json!([pending.clone()]))
        };

        let state = ScriptedAutoLoadServerState::new(
            vec![
                initial_reply,
                ScriptedAutoLoadReply::ok(serde_json::json!([if final_metadata {
                    market
                } else {
                    pending
                }])),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.gamma_client = PolymarketGammaHttpClient::new(
            Some(format!("http://{addr}")),
            2,
            RetryConfig {
                max_retries: 1,
                initial_delay_ms: 1,
                max_delay_ms: 1,
                jitter_ms: 0,
                immediate_first: true,
                ..Default::default()
            },
        )
        .unwrap();

        cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &instrument);
        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument.id());
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &instrument);

        let MarketWsMessage::MarketResolved(mut message) =
            make_market_resolved(TEST_CONDITION_ID, &ids[0], &ids[1])
        else {
            unreachable!()
        };

        message.winning_outcome = outcomes[0].clone();
        handle_market_message(MarketWsMessage::MarketResolved(message), &ctx);
        ctx.wait_for_tasks().await;
        let events = from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        assert_eq!(state.queries.lock().len(), 2);
        assert_eq!(
            count_instrument_close_events(&events),
            usize::from(final_metadata)
        );
        assert_eq!(
            ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID),
            final_metadata,
        );
        assert!(ctx.pending_resolutions.is_empty());
        assert_eq!(ctx.resolve_poll_watchlist.read().is_empty(), final_metadata);
    }

    #[rstest]
    #[tokio::test]
    async fn v2_resolution_rejects_cached_outcome_conflicts(
        #[values("unchanged", "swapped", "loser")] conflict: &str,
        #[values(false, true)] websocket: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!("v2");
        let ids: Vec<String> = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        market["positionIds"] = serde_json::json!(ids);
        market["resolutionStatus"] = serde_json::json!("resolved");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        let instruments = instruments_from_gamma_fixture(market.clone());
        let mut outcomes: Vec<String> = from_str(market["outcomes"].as_str().unwrap()).unwrap();
        match conflict {
            "swapped" => outcomes.swap(0, 1),
            "loser" => outcomes[1] = "Conflicting loser".into(),
            _ => {}
        }

        market["outcomes"] = serde_json::json!(to_string(&outcomes).unwrap());
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([market]));
        let addr = start_mock_server(state).await;
        let (ctx, mut data_rx) = make_ws_ctx_with_gamma_base_url(&format!("http://{addr}"));
        for instrument in &instruments {
            cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, instrument);
            ctx.subscriptions
                .active_instrument_close_subs
                .insert(instrument.id());
            upsert_data_resolve_watch_entry_from_instrument(
                &ctx.resolve_poll_watchlist,
                instrument,
            );
        }

        if websocket {
            let MarketWsMessage::MarketResolved(mut message) =
                make_market_resolved(TEST_CONDITION_ID, &ids[0], &ids[1])
            else {
                unreachable!()
            };

            message.winning_outcome = outcomes[0].clone();
            handle_market_message(MarketWsMessage::MarketResolved(message), &ctx);
            wait_until_async(
                || async { ctx.task_group.as_ref().unwrap().all_finished() },
                StdDuration::from_secs(3),
            )
            .await;
        } else {
            let clob = PolymarketClobPublicClient::new(Some(format!("http://{addr}")), 5).unwrap();
            fetch_and_apply_resolutions_by_condition_ids(
                &ctx.gamma_client,
                &clob,
                &ctx.resolve_context(),
                &[TEST_CONDITION_ID.into()],
                ResolveBatchErrorMode::Continue,
                false,
                true,
            )
            .await;
        }

        let events = from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();
        let expected = conflict == "unchanged";
        assert_eq!(
            count_instrument_close_events(&events),
            if expected { 2 } else { 0 }
        );
        assert_eq!(
            ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID),
            expected
        );
        assert_eq!(
            ctx.resolve_poll_watchlist
                .read()
                .contains_key(TEST_CONDITION_ID),
            !expected
        );

        if !expected {
            assert!(events.is_empty());
        }
    }

    #[derive(Clone, Copy)]
    enum DeferredResolutionAction {
        Unsubscribe,
        Reset,
        Reconnect,
        Retire,
    }

    #[rstest]
    #[case::rejected(false)]
    #[case::accepted(true)]
    #[tokio::test]
    async fn automatic_poll_waits_for_pending_sibling_admission(#[case] accepted: bool) {
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let mut resolved = gamma_market_future_closed_fixture_value();
        resolved["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([gamma_market_recheck_fixture_value()]),
                release.clone(),
            )],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                resolved.clone()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        // Zero debounce would let the auto-load task drain between the paired
        // resolution subscribes and misalign the positional scripted replies.
        client.config.auto_load_debounce_ms = 100;
        client.config.resolve_poll_enabled = true;
        client.config.resolve_poll_interval_secs = 1;
        client.config.resolve_poll_grace_secs = 0;
        client.config.resolve_poll_max_wait_secs = 300;
        client.connect().await.unwrap();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "pending-sibling-admission",
            move |_| accepted,
        )));
        let mut sibling = instruments_from_gamma_fixture(resolved)
            .into_iter()
            .find(|instrument| instrument.id() == fixture_no_instrument_id())
            .unwrap();

        if let InstrumentAny::BinaryOption(binary) = &mut sibling {
            binary.expiration_ns =
                UnixNanos::from(client.clock.get_time_ns().as_u64() - 1_000_000_000);
        }

        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &sibling,
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &sibling,
            PositionId::new("P-POLL-ADMISSION"),
        );
        subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
        wait_until_async(
            || async {
                state
                    .queries
                    .lock()
                    .iter()
                    .any(|query| query.closed.is_none())
            },
            StdDuration::from_secs(3),
        )
        .await;

        let mut events = collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
            count_instrument_close_events(events) >= 1
        })
        .await;

        assert!(
            matches!(events.as_slice(), [DataEvent::Data(NautilusData::InstrumentStatus(status)), DataEvent::Data(NautilusData::InstrumentClose(close))]
            if status.instrument_id == sibling.id() && close.instrument_id == sibling.id())
        );

        let admission_started_at = client.clock.get_time_ns();
        release.add_permits(1);
        wait_until_async(
            || async {
                !client
                    .subscriptions
                    .active_instrument_close_subs
                    .contains(&fixture_yes_instrument_id())
            },
            StdDuration::from_secs(3),
        )
        .await;

        let admitted_id = fixture_yes_instrument_id();
        assert!(!client.instruments.contains_key(&admitted_id));
        assert!(!client.subscriptions.is_token_open(TEST_TOKEN_ID_YES));
        client.disconnect().await.unwrap();
        events.extend(std::iter::from_fn(|| data_rx.try_recv().ok()));

        if accepted {
            let [
                _,
                _,
                DataEvent::Data(NautilusData::Instrument(published)),
                DataEvent::Data(NautilusData::InstrumentStatus(status)),
                DataEvent::Data(NautilusData::InstrumentClose(close)),
            ] = events.as_slice()
            else {
                panic!("Expected admitted instrument, status and close events, was {events:?}");
            };

            let observed_at = status.ts_init;
            assert!(observed_at > admission_started_at);
            assert_eq!(published.id(), admitted_id);
            assert_eq!(status.instrument_id, published.id());
            assert_eq!(close.instrument_id, published.id());
            assert_eq!(published.ts_init(), observed_at);
            assert_eq!(published.ts_event(), observed_at);
            assert_eq!(crate::filters::market_closed(published), Some(true));
            assert_eq!(status.ts_event, observed_at);
            assert_eq!(close.ts_init, observed_at);
            assert_eq!(close.ts_event, observed_at);
        }

        assert_eq!(
            count_instrument_close_events(&events),
            1 + usize::from(accepted)
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            1 + usize::from(accepted)
        );
        assert!(client.deferred_resolutions.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
    }

    #[rstest]
    #[case::unsubscribe(DeferredResolutionAction::Unsubscribe)]
    #[case::reset(DeferredResolutionAction::Reset)]
    #[case::reconnect(DeferredResolutionAction::Reconnect)]
    #[case::retire(DeferredResolutionAction::Retire)]
    #[tokio::test]
    async fn deferred_resolution_respects_owner_lifecycle(
        #[case] action: DeferredResolutionAction,
    ) {
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::gated(serde_json::json!([market.clone()]), release.clone()),
                ScriptedAutoLoadReply::ok(serde_json::json!([market.clone()])),
                ScriptedAutoLoadReply::ok(serde_json::json!([market])),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        // Zero debounce would let the auto-load task drain between the paired
        // resolution subscribes and misalign the positional scripted replies.
        client.config.auto_load_debounce_ms = 100;
        client.connect().await.unwrap();
        let instrument_id = fixture_yes_instrument_id();
        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(3),
        )
        .await;

        if matches!(action, DeferredResolutionAction::Retire) {
            let mut instrument =
                instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());

            if let InstrumentAny::BinaryOption(binary) = &mut instrument {
                binary.expiration_ns = UnixNanos::from(1);
                crate::filters::set_market_closed(binary, true);
            }

            cache_instrument_unchecked(
                &client.instruments,
                &client.subscriptions.token_meta,
                &instrument,
            );
        }

        let ctx = make_client_ws_ctx(&client);

        for _ in 0..2 {
            handle_market_message(
                make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
                &ctx,
            );
        }

        wait_until_async(
            || async {
                client.deferred_resolutions.contains_key(&instrument_id)
                    && !client.pending_resolutions.contains_key(TEST_CONDITION_ID)
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(data_rx.try_recv().is_err());

        match action {
            DeferredResolutionAction::Unsubscribe => {
                client
                    .unsubscribe_instrument_status(&UnsubscribeInstrumentStatus::new(
                        instrument_id,
                        Some(client.client_id),
                        None,
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                    ))
                    .unwrap();
                assert!(client.deferred_resolutions.contains_key(&instrument_id));
                client
                    .unsubscribe_instrument_close(&UnsubscribeInstrumentClose::new(
                        instrument_id,
                        Some(client.client_id),
                        None,
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                    ))
                    .unwrap();
                assert!(client.deferred_resolutions.is_empty());
                release.add_permits(1);
            }
            DeferredResolutionAction::Reset => {
                client.reset().unwrap();
                release.add_permits(1);
                client.connect().await.unwrap();
            }
            DeferredResolutionAction::Reconnect => {
                client.disconnect().await.unwrap();
                release.add_permits(1);
                client.connect().await.unwrap();
            }
            DeferredResolutionAction::Retire => {
                client
                    .subscriptions
                    .retire_expired(client.clock.get_time_ns())
                    .await;
                release.add_permits(1);
            }
        }

        let expected_closes = usize::from(matches!(
            action,
            DeferredResolutionAction::Reconnect | DeferredResolutionAction::Retire
        ));

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
            if expected_closes == 1 {
                count_instrument_close_events(events) == 1
            } else {
                state.completed_replies.load(Ordering::SeqCst) >= 1
            }
        })
        .await;

        client.disconnect().await.unwrap();

        assert_eq!(count_instrument_close_events(&events), expected_closes);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            expected_closes
        );
        assert!(client.deferred_resolutions.is_empty());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[rstest]
    #[case::rejected(false)]
    #[case::accepted(true)]
    #[tokio::test]
    async fn websocket_resolution_waits_for_instrument_filter_admission(#[case] accepted: bool) {
        let release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::gated(
                    serde_json::json!([gamma_market_recheck_fixture_value()]),
                    release.clone(),
                ),
                ScriptedAutoLoadReply::ok(serde_json::json!(
                    [gamma_market_recheck_fixture_value()]
                )),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        client.config.auto_load_debounce_ms = 0;
        client.connect().await.unwrap();
        let filter_calls = Arc::new(AtomicUsize::new(0));
        let calls = filter_calls.clone();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "resolution-admission",
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                accepted
            },
        )));

        subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(3),
        )
        .await;
        let ctx = make_client_ws_ctx(&client);
        handle_market_message(
            make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
            &ctx,
        );
        wait_until_async(
            || async { !client.pending_resolutions.contains_key(TEST_CONDITION_ID) },
            StdDuration::from_secs(3),
        )
        .await;
        let early_events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(filter_calls.load(Ordering::SeqCst), 0);
        assert_eq!(count_instrument_close_events(&early_events), 0);
        assert!(early_events.is_empty());

        release.add_permits(1);
        wait_until_async(
            || async {
                !client
                    .subscriptions
                    .active_instrument_close_subs
                    .contains(&fixture_yes_instrument_id())
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.disconnect().await.unwrap();
        let events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        assert!(filter_calls.load(Ordering::SeqCst) > 0);
        assert_eq!(
            count_instrument_close_events(&events),
            usize::from(accepted)
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            usize::from(accepted)
        );
        assert!(client.deferred_resolutions.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[rstest]
    #[case::closed_reply(true)]
    #[case::stale_open_reply(false)]
    #[tokio::test]
    async fn auto_load_resolution_preserves_pending_valid_sibling(#[case] closed_reply: bool) {
        let mut resolved = gamma_market_future_closed_fixture_value();
        resolved["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        let sibling_reply = if closed_reply {
            resolved.clone()
        } else {
            gamma_market_recheck_fixture_value()
        };

        let release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([resolved])),
                ScriptedAutoLoadReply::gated(serde_json::json!([sibling_reply]), release.clone()),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        // Zero debounce would let the auto-load task drain between the paired
        // resolution subscribes and misalign the positional scripted replies.
        client.config.auto_load_debounce_ms = 100;
        client.config.auto_load_max_retries = 0;
        client.connect().await.unwrap();
        let guard = client.subscriptions.ws_sub_mutex.clone().lock_owned().await;
        subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
        wait_until_async(
            || async { client.pending_resolutions.contains_key(TEST_CONDITION_ID) },
            StdDuration::from_secs(3),
        )
        .await;
        subscribe_test_resolution(&mut client, fixture_no_instrument_id());
        wait_until_async(
            || async { state.queries.lock().len() == 2 },
            StdDuration::from_secs(3),
        )
        .await;
        drop(guard);

        let mut events = collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
            count_instrument_close_events(events) == 1
        })
        .await;

        assert_eq!(count_instrument_close_events(&events), 1);

        release.add_permits(1);
        events.extend(
            collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
                count_instrument_close_events(events) == 1
            })
            .await,
        );

        client.disconnect().await.unwrap();

        let mut closes = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::InstrumentClose(close)) => Some((
                    close.instrument_id,
                    close.close_price.as_decimal(),
                    close.close_type,
                )),
                _ => None,
            })
            .collect::<Vec<_>>();

        closes.sort_unstable_by_key(|close| close.0);
        let mut expected = vec![
            (
                fixture_yes_instrument_id(),
                rust_decimal::Decimal::ONE,
                InstrumentCloseType::ContractExpired,
            ),
            (
                fixture_no_instrument_id(),
                rust_decimal::Decimal::ZERO,
                InstrumentCloseType::ContractExpired,
            ),
        ];
        expected.sort_unstable_by_key(|close| close.0);

        assert_eq!(closes, expected);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            2
        );
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[rstest]
    #[case::open(false)]
    #[case::closed_auto_load(true)]
    #[tokio::test]
    async fn resolution_websocket_delivers_on_enabled_wire_and_unsubscribes(
        #[case] closed_auto_load: bool,
    ) {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(if closed_auto_load {
            serde_json::json!([])
        } else {
            serde_json::json!([gamma_market_recheck_fixture_value()])
        });

        *state.resolution_on_subscribe.lock() = Some(
            serde_json::to_value(make_market_resolved(
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                TEST_TOKEN_ID_NO,
            ))
            .unwrap(),
        );
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        client.connect().await.unwrap();

        if closed_auto_load {
            *state.gamma_response.lock().await = Some(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]));
        }

        let guard = client.subscriptions.ws_sub_mutex.clone().lock_owned().await;
        subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
        drop(guard);

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(5), |events| {
            count_instrument_close_events(events) == 1
        })
        .await;

        wait_until_async(
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["operation"] == "unsubscribe")
            },
            StdDuration::from_secs(3),
        )
        .await;

        let payloads = state.market_payloads.lock().await.clone();
        client.disconnect().await.unwrap();

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            1
        );
        assert_eq!(count_instrument_close_events(&events), 1);
        assert!(payloads.iter().any(|payload| {
            payload["custom_feature_enabled"] == true
                && payload["assets_ids"] == serde_json::json!([TEST_TOKEN_ID_YES])
        }));
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[rstest]
    #[case::automatic(true)]
    #[case::manual_only(false)]
    #[tokio::test]
    async fn resolution_timeout_releases_wire_and_preserves_manual_recovery(
        #[case] polling: bool,
        #[values(false, true)] keep_quotes: bool,
    ) {
        let state = TestServerState::default();
        *state.gamma_response.lock().await =
            Some(serde_json::json!([gamma_market_recheck_fixture_value()]));
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        client.config.resolve_poll_enabled = polling;
        client.config.resolve_poll_interval_secs = 1;
        client.config.resolve_poll_grace_secs = 0;
        client.config.resolve_poll_max_wait_secs = 300;
        client.connect().await.unwrap();
        let instrument_id = fixture_yes_instrument_id();
        subscribe_test_resolution(&mut client, instrument_id);
        if keep_quotes {
            client
                .subscribe_quotes(SubscribeQuotes::new(
                    instrument_id,
                    Some(client.client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap();
        }

        wait_until_async(
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["assets_ids"] == serde_json::json!([TEST_TOKEN_ID_YES]))
            },
            StdDuration::from_secs(3),
        )
        .await;

        {
            let mut entries = client.resolve_poll_watchlist.write();
            entries.get_mut(TEST_CONDITION_ID).unwrap().expiration_ns = UnixNanos::default();
        }

        wait_until_async(
            || async {
                client
                    .resolve_poll_watchlist
                    .read()
                    .get(&TEST_CONDITION_ID.to_string())
                    .unwrap()
                    .paused
            },
            StdDuration::from_secs(3),
        )
        .await;

        if !keep_quotes {
            wait_until_async(
                || async {
                    state
                        .market_payloads
                        .lock()
                        .await
                        .iter()
                        .any(|payload| payload["operation"] == "unsubscribe")
                },
                StdDuration::from_secs(3),
            )
            .await;
        }

        assert_eq!(
            client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TEST_TOKEN_ID_YES)),
            keep_quotes
        );
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&instrument_id)
        );

        let mut market = gamma_market_future_closed_fixture_value();
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        *state.gamma_response.lock().await = Some(serde_json::json!([market]));
        client
            .request_data(RequestCustomData::new(
                client.client_id,
                DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .unwrap();

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(5), |events| {
            events.iter().any(is_resolve_response)
        })
        .await;

        client.disconnect().await.unwrap();

        assert_eq!(count_instrument_close_events(&events), 1);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            1
        );
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
    }

    #[rstest]
    #[case::data_only(false)]
    #[case::position_owned(true)]
    #[tokio::test]
    async fn resolution_unsubscribe_removes_data_owner_without_cached_instrument(
        #[case] position_owned: bool,
    ) {
        let state = TestServerState::default();
        let addr = start_mock_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client_with_new_markets(addr, true);
        client.ws_client.connect().await.unwrap();
        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        let instrument_id = instrument.id();
        client.instruments.insert(instrument_id, instrument.clone());
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["assets_ids"] == serde_json::json!([TEST_TOKEN_ID_YES]))
            },
            StdDuration::from_secs(3),
        )
        .await;

        if position_owned {
            upsert_resolve_watch_entry_from_instrument(
                &client.resolve_poll_watchlist,
                &instrument,
                PositionId::new("P-1"),
            );
        }

        client.instruments.remove(&instrument_id);
        client
            .unsubscribe_instrument_status(&UnsubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["operation"] == "unsubscribe")
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.disconnect().await.unwrap();

        let watch = client
            .resolve_poll_watchlist
            .read()
            .get(&TEST_CONDITION_ID.to_string())
            .cloned();
        assert_eq!(watch.is_some(), position_owned);
        assert!(client.subscriptions.ws_open_tokens.is_empty());

        if let Some(watch) = watch {
            let tracked = watch.tracked.get(TEST_TOKEN_ID_YES).unwrap();
            assert!(!tracked.has_data_subscription);
            assert_eq!(tracked.open_position_ids.len(), 1);
        }
    }

    #[rstest]
    #[case::remove_status(true)]
    #[case::remove_close(false)]
    #[tokio::test]
    async fn resolution_unsubscribe_preserves_the_other_event_type(
        #[case] remove_status: bool,
        #[values(false, true)] evict_cache: bool,
    ) {
        let state = TestServerState::default();
        let addr = start_mock_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        let instrument_id = instrument.id();
        client.instruments.insert(instrument_id, instrument);
        subscribe_test_resolution(&mut client, instrument_id);
        if evict_cache {
            client.instruments.remove(&instrument_id);
        }

        if remove_status {
            client
                .unsubscribe_instrument_status(&UnsubscribeInstrumentStatus::new(
                    instrument_id,
                    Some(client.client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap();
        } else {
            client
                .unsubscribe_instrument_close(&UnsubscribeInstrumentClose::new(
                    instrument_id,
                    Some(client.client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap();
        }

        let watch = client
            .resolve_poll_watchlist
            .read()
            .get(&TEST_CONDITION_ID.to_string())
            .cloned()
            .unwrap();
        assert!(
            watch
                .tracked
                .get(TEST_TOKEN_ID_YES)
                .unwrap()
                .has_data_subscription
        );
        assert_eq!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id),
            !remove_status
        );
        assert_eq!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&instrument_id),
            remove_status
        );

        apply_condition_resolution(
            &client.resolution_context(),
            TEST_CONDITION_ID,
            TEST_TOKEN_ID_YES,
            "Yes",
        )
        .await;
        let mut statuses = 0;
        let mut closes = 0;

        while let Ok(event) = data_rx.try_recv() {
            match event {
                DataEvent::Data(NautilusData::InstrumentStatus(status)) => {
                    assert_eq!(status.instrument_id, instrument_id);
                    statuses += 1;
                }
                DataEvent::Data(NautilusData::InstrumentClose(close)) => {
                    assert_eq!(close.instrument_id, instrument_id);
                    assert_eq!(close.close_price.as_decimal(), rust_decimal::Decimal::ONE);
                    closes += 1;
                }
                _ => {}
            }
        }

        assert_eq!(statuses, usize::from(!remove_status));
        assert_eq!(closes, usize::from(remove_status));
        assert!(client.resolve_poll_watchlist.read().is_empty());
    }

    #[tokio::test]
    async fn manual_resolution_selection_pauses_and_releases_wire() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await =
            Some(serde_json::json!([gamma_market_recheck_fixture_value()]));
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        client.config.resolve_poll_enabled = true;
        let instrument_id = fixture_yes_instrument_id();
        // Connect only the transport, without starting the automatic poll task
        client.ws_client.connect().await.unwrap();
        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["assets_ids"] == serde_json::json!([TEST_TOKEN_ID_YES]))
            },
            StdDuration::from_secs(3),
        )
        .await;

        {
            let mut entries = client.resolve_poll_watchlist.write();
            entries.get_mut(TEST_CONDITION_ID).unwrap().expiration_ns = UnixNanos::default();
        }

        client
            .request_data(RequestCustomData::new(
                client.client_id,
                DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .unwrap();

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(5), |events| {
            events.iter().any(is_resolve_response)
        })
        .await;

        wait_until_async(
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["operation"] == "unsubscribe")
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.disconnect().await.unwrap();

        let watch = client
            .resolve_poll_watchlist
            .read()
            .get(&TEST_CONDITION_ID.to_string())
            .cloned()
            .unwrap();
        assert!(watch.paused);
        assert_eq!(watch.expiration_ns, UnixNanos::default());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&instrument_id)
        );
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert_eq!(count_instrument_close_events(&events), 0);
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
        );
    }

    #[rstest]
    #[case::invalid_tick(true, false)]
    #[case::missing_token(false, true)]
    #[case::filtered(false, false)]
    #[tokio::test]
    async fn auto_load_resolution_does_not_promote_unadmitted_intent(
        #[case] invalid_tick: bool,
        #[case] missing_token: bool,
        #[values(false, true)] positive_probe: bool,
    ) {
        let mut market = gamma_market_future_closed_fixture_value();
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        if invalid_tick {
            market["orderPriceMinTickSize"] = serde_json::json!(0);
        }

        let reply = ScriptedAutoLoadReply::ok(serde_json::json!([market]));

        let state = if positive_probe {
            ScriptedAutoLoadServerState::new(
                vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
                vec![reply],
            )
        } else {
            ScriptedAutoLoadServerState::new(vec![reply.clone()], vec![reply])
        };

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_max_retries = 0;
        let filter_calls = Arc::new(AtomicUsize::new(0));
        let calls = filter_calls.clone();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "reject-all",
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                false
            },
        )));

        let instrument_id = if missing_token {
            fixture_instrument_id(TEST_CONDITION_ID, "MISSING_TOKEN")
        } else {
            fixture_yes_instrument_id()
        };

        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(data_rx.try_recv().is_err());
        assert_eq!(
            filter_calls.load(Ordering::SeqCst),
            usize::from(!invalid_tick && !missing_token)
        );
        assert!(client.instruments.is_empty());
        assert!(client.subscriptions.token_meta.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(client.pending_resolutions.is_empty());
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert_eq!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id),
            invalid_tick || missing_token
        );
        assert_eq!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&instrument_id),
            invalid_tick || missing_token
        );
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_resolution_settles_existing_owner_not_missing_sibling(
        #[values(false, true)] position_owned: bool,
        #[values(false, true)] invalid_tick: bool,
    ) {
        let mut market = gamma_market_future_closed_fixture_value();
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        let instrument = instrument_from_gamma_fixture(market.clone());
        if invalid_tick {
            market["orderPriceMinTickSize"] = serde_json::json!(0);
        }

        let reply = ScriptedAutoLoadReply::ok(serde_json::json!([market]));
        let state = ScriptedAutoLoadServerState::new(vec![reply.clone()], vec![reply]);
        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_max_retries = 0;
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );

        if position_owned {
            upsert_resolve_watch_entry_from_instrument(
                &client.resolve_poll_watchlist,
                &instrument,
                PositionId::new("P-ADMITTED"),
            );
        } else {
            subscribe_test_resolution(&mut client, instrument.id());
        }

        subscribe_test_resolution(
            &mut client,
            fixture_instrument_id(TEST_CONDITION_ID, "MISSING_TOKEN"),
        );
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;
        let mut statuses = Vec::new();
        let mut closes = Vec::new();

        while let Ok(event) = data_rx.try_recv() {
            match event {
                DataEvent::Data(NautilusData::InstrumentStatus(status)) => statuses.push(status),
                DataEvent::Data(NautilusData::InstrumentClose(close)) => closes.push(close),
                _ => {}
            }
        }

        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].instrument_id, instrument.id());
        assert_eq!(statuses[0].action, MarketStatusAction::Close);
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0].instrument_id, instrument.id());
        assert_eq!(
            closes[0].close_price.as_decimal(),
            rust_decimal::Decimal::ONE
        );
        assert_eq!(closes[0].close_type, InstrumentCloseType::ContractExpired);
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.pending_resolutions.is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[tokio::test]
    async fn unusable_closed_auto_load_preserves_explicit_manual_resolution() {
        let mut unusable = gamma_market_future_closed_fixture_value();
        unusable["clobTokenIds"] = Value::String("[]".to_string());
        let mut resolved = gamma_market_future_closed_fixture_value();
        resolved["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([unusable.clone()])),
                ScriptedAutoLoadReply::ok(serde_json::json!([resolved])),
            ],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([unusable]))],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();
        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(client.instruments.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(data_rx.try_recv().is_err());

        let params = Params::new(
            [(
                "condition_id".to_string(),
                Value::String(TEST_CONDITION_ID.to_string()),
            )]
            .into(),
        );

        client
            .request_data(RequestCustomData::new(
                client.client_id,
                DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                Some(params),
            ))
            .unwrap();

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(5), |events| {
            events.iter().any(is_resolve_response)
        })
        .await;

        assert_eq!(count_instrument_close_events(&events), 1);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            1
        );
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
    }

    #[rstest]
    #[case::ctf("v1", true)]
    #[case::v2_closed("v2", true)]
    #[case::v2_resolved("v2", false)]
    #[tokio::test]
    async fn closed_auto_load_retries_transient_hydration_and_applies_resolution(
        #[case] version: &str,
        #[case] closed: bool,
    ) {
        let mut transient = gamma_market_future_closed_fixture_value();
        let mut hydrated = gamma_market_future_closed_fixture_value();
        hydrated["closed"] = serde_json::json!(closed);
        hydrated["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        transient["version"] = serde_json::json!(version);
        hydrated["version"] = serde_json::json!(version);

        if version == "v2" {
            transient["positionIds"] = serde_json::json!([]);
            hydrated["positionIds"] = from_str(hydrated["clobTokenIds"].as_str().unwrap()).unwrap();
            hydrated["clobTokenIds"] = serde_json::json!("[\"101\",\"202\"]");
            transient["resolutionStatus"] = serde_json::json!("active");
            hydrated["resolutionStatus"] = serde_json::json!("resolved");
        } else {
            transient["clobTokenIds"] = Value::String("[]".to_string());
        }

        let transient_reply = ScriptedAutoLoadReply::ok(serde_json::json!([transient]));
        let hydration_release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                transient_reply.clone(),
                ScriptedAutoLoadReply::gated(
                    serde_json::json!([hydrated]),
                    hydration_release.clone(),
                ),
            ],
            vec![transient_reply],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        // Zero debounce would let the auto-load task drain between the paired
        // resolution subscribes and misalign the positional scripted replies.
        client.config.auto_load_debounce_ms = 100;
        client.config.auto_load_max_retries = 1;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;
        let instrument_id = fixture_yes_instrument_id();

        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async { state.queries.lock().len() == 3 },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 2);
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );

        hydration_release.add_permits(1);
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;
        let events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        let statuses = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::InstrumentStatus(status)) => Some(status),
                _ => None,
            })
            .collect::<Vec<_>>();

        let closes = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::InstrumentClose(close)) => Some(close),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].instrument_id, instrument_id);
        assert_eq!(statuses[0].action, MarketStatusAction::Close);
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0].instrument_id, instrument_id);
        assert_eq!(
            closes[0].close_price.as_decimal(),
            rust_decimal::Decimal::ONE
        );
        assert_eq!(closes[0].close_type, InstrumentCloseType::ContractExpired);
        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 3);
        assert_eq!(
            state.queries.lock().as_slice(),
            &[
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
            ],
        );
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.pending_resolutions.is_empty());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[tokio::test]
    async fn closed_auto_load_retry_exhaustion_retains_resolution_intents() {
        let mut transient = gamma_market_future_closed_fixture_value();
        transient["clobTokenIds"] = Value::String("[]".to_string());
        let transient_reply = ScriptedAutoLoadReply::ok(serde_json::json!([transient]));

        let state = ScriptedAutoLoadServerState::new(
            vec![transient_reply.clone(), transient_reply.clone()],
            vec![transient_reply.clone(), transient_reply],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        // Zero debounce would let the auto-load task drain between the paired
        // resolution subscribes and misalign the positional scripted replies.
        client.config.auto_load_debounce_ms = 100;
        client.config.auto_load_max_retries = 1;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;
        let instrument_id = fixture_yes_instrument_id();

        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 4);
        assert_eq!(
            state.queries.lock().as_slice(),
            &[
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
            ],
        );
        assert!(data_rx.try_recv().is_err());
        assert!(client.instruments.is_empty());
        assert!(client.subscriptions.token_meta.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(client.pending_resolutions.is_empty());
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&instrument_id)
        );
    }

    #[tokio::test]
    async fn auto_load_resolution_cancellation_clears_pending_barrier() {
        let mut market = gamma_market_future_closed_fixture_value();
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        let guard = client.subscriptions.ws_sub_mutex.clone().lock_owned().await;
        subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
        wait_until_async(
            || async { client.pending_resolutions.contains_key(TEST_CONDITION_ID) },
            StdDuration::from_secs(3),
        )
        .await;
        client.tasks.abort();
        client
            .await_tasks_with_timeout(Duration::from_secs(2))
            .await
            .unwrap();
        drop(guard);

        assert!(client.pending_resolutions.is_empty());
        assert!(
            !client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );

        while let Ok(event) = data_rx.try_recv() {
            assert!(!matches!(
                event,
                DataEvent::Data(
                    NautilusData::InstrumentStatus(_) | NautilusData::InstrumentClose(_)
                )
            ));
        }
    }

    #[tokio::test]
    async fn resolution_unsubscribe_does_not_subscribe_quotes_before_auto_load() {
        let release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([gamma_market_recheck_fixture_value()]),
                release.clone(),
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        let instrument_id = fixture_yes_instrument_id();
        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(3),
        )
        .await;

        client
            .unsubscribe_instrument_status(&UnsubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async { client.tasks.len() == 1 },
            StdDuration::from_secs(3),
        )
        .await;
        let subscribed_before_load = !state.market_payloads.lock().await.is_empty();
        release.add_permits(1);
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(!subscribed_before_load);
        assert!(client.instruments.contains_key(&instrument_id));
        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(client.resolve_poll_watchlist.read().is_empty());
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
    #[case(true)]
    #[case(false)]
    #[tokio::test]
    async fn closure_refresh_closed_wins_stale_auto_load_open(#[case] open_completes_last: bool) {
        let open_reply = if open_completes_last {
            ScriptedAutoLoadReply::delayed(
                serde_json::json!([gamma_market_expired_fixture_value()]),
                Duration::from_millis(200),
            )
        } else {
            ScriptedAutoLoadReply::ok(serde_json::json!([gamma_market_expired_fixture_value()]))
        };

        let mut closed_market = gamma_market_expired_fixture_value();
        closed_market["closed"] = Value::Bool(true);

        let state = ScriptedAutoLoadServerState::new(
            vec![
                open_reply,
                ScriptedAutoLoadReply::ok(serde_json::json!([closed_market])),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let mut carried = instrument_from_gamma_fixture(gamma_market_expired_fixture_value());
        if let InstrumentAny::BinaryOption(binary) = &mut carried {
            binary.expiration_ns = UnixNanos::from(1);
            crate::filters::set_market_closed(binary, false);
        }

        let instrument_id = carried.id();
        client.instruments.insert(instrument_id, carried);
        client.subscriptions.active_quote_subs.insert(instrument_id);
        client.queue_pending_load(instrument_id);

        wait_until_async(
            || {
                let state = state.clone();
                async move { !state.queries.lock().is_empty() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        if !open_completes_last {
            wait_until_async(
                || {
                    let client = &client;
                    async move {
                        client
                            .subscriptions
                            .token_meta
                            .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
                    }
                },
                StdDuration::from_secs(3),
            )
            .await;

            while data_rx.try_recv().is_ok() {}
        }

        crate::data::instruments::refresh_expired_market_closure(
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
        client
            .subscriptions
            .retire_condition(TEST_CONDITION_ID, [instrument_id], None)
            .await;
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.completed_replies.load(Ordering::SeqCst) == 2 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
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

        while let Ok(event) = data_rx.try_recv() {
            if let DataEvent::Data(NautilusData::Instrument(instrument)) = event {
                assert_ne!(crate::filters::market_closed(&instrument), Some(false));
            }
        }
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_expired_open_instrument_is_cached_and_subscribed() {
        let filter_calls = Arc::new(AtomicUsize::new(0));

        let state = ExpiredAutoLoadServerState {
            queries: Arc::new(Mutex::new(Vec::new())),
            open_response: serde_json::json!([gamma_market_expired_fixture_value()]),
            closed_response: serde_json::json!([]),
            market_payloads: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        };

        let addr = start_expired_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        let filter_calls_clone = filter_calls.clone();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "count-calls",
            move |_| {
                filter_calls_clone.fetch_add(1, Ordering::SeqCst);
                true
            },
        )));

        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 3;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;

        let instrument_id = fixture_yes_instrument_id();
        let auto_load_scheduled = client.auto_load_scheduled.clone();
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
            .expect("subscribe_quotes should queue auto-load");

        let emitted_instrument = tokio::time::timeout(StdDuration::from_secs(3), async {
            loop {
                match data_rx.recv().await {
                    Some(DataEvent::Data(NautilusData::Instrument(instrument)))
                        if instrument.id() == instrument_id =>
                    {
                        return instrument;
                    }
                    Some(_) => {}
                    None => panic!("data event channel closed before instrument publication"),
                }
            }
        })
        .await
        .expect("timed out waiting for instrument publication");

        wait_until_async(
            || {
                let state = state.clone();
                let auto_load_scheduled = auto_load_scheduled.clone();

                async move {
                    !state.market_payloads.lock().await.is_empty()
                        && !auto_load_scheduled.load(Ordering::Acquire)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            *state.queries.lock(),
            vec![ExpiredAutoLoadQuery {
                condition_ids: Some(TEST_CONDITION_ID.to_string()),
                closed: None,
            }],
        );
        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert_eq!(emitted_instrument.raw_symbol().as_str(), TEST_TOKEN_ID_YES);
        assert_eq!(filter_calls.load(Ordering::SeqCst), 2);
        assert!(
            !client
                .subscriptions
                .pending_auto_loads
                .lock()
                .contains(&instrument_id)
        );

        let payloads = state.market_payloads.lock().await.clone();
        assert_eq!(
            payloads,
            vec![serde_json::json!({
                "assets_ids": [TEST_TOKEN_ID_YES],
                "type": "market",
                "initial_dump": true,
            })],
        );

        client
            .ws_client
            .disconnect()
            .await
            .expect("disconnect failed");
    }

    #[rstest]
    #[case::past_end(true, true)]
    #[case::future_end(false, true)]
    #[case::not_accepting_orders(false, false)]
    #[tokio::test]
    async fn auto_load_open_outcome_is_independent_of_end_date_and_accepting_orders(
        #[case] past_end: bool,
        #[case] accepting_orders: bool,
    ) {
        let mut market = if past_end {
            gamma_market_expired_fixture_value()
        } else {
            gamma_market_recheck_fixture_value()
        };

        market["acceptingOrders"] = Value::Bool(accepting_orders);

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let instrument_id = fixture_yes_instrument_id();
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
            .expect("missing open instrument subscription should queue auto-load");

        wait_until_async(
            || {
                let state = state.clone();
                async move { !state.market_payloads.lock().await.is_empty() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            state.queries.lock().as_slice(),
            &[ExpiredAutoLoadQuery {
                condition_ids: Some(TEST_CONDITION_ID.to_string()),
                closed: None,
            }],
        );
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert_eq!(state.market_payloads.lock().await.len(), 1);

        let mut published_requested = false;
        while let Ok(DataEvent::Data(NautilusData::Instrument(instrument))) = data_rx.try_recv() {
            published_requested |= instrument.id() == instrument_id;
        }

        assert!(published_requested);
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_open_condition_retries_when_requested_token_is_missing() {
        const MISSING_TOKEN: &str =
            "99999999999999999999999999999999999999999999999999999999999999999";
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([market.clone()])),
                ScriptedAutoLoadReply::ok(serde_json::json!([market.clone()])),
                ScriptedAutoLoadReply::ok(serde_json::json!([market])),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 2;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;

        let instrument_id = fixture_instrument_id(TEST_CONDITION_ID, MISSING_TOKEN);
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
            .expect("missing token subscription should queue auto-load");

        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() >= 3 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            state.queries.lock().as_slice(),
            &[
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
            ],
        );
        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(
            !client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(MISSING_TOKEN))
        );
    }

    #[rstest]
    #[case::absent(false)]
    #[case::unusable_tokens(true)]
    #[tokio::test]
    async fn auto_load_unclassifiable_condition_remains_unknown_through_retry_budget(
        #[case] unusable_tokens: bool,
    ) {
        let normal_response = if unusable_tokens {
            let mut market = gamma_market_recheck_fixture_value();
            market["clobTokenIds"] = Value::String("[]".to_string());
            serde_json::json!([market])
        } else {
            serde_json::json!([])
        };

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(normal_response.clone()),
                ScriptedAutoLoadReply::ok(normal_response.clone()),
                ScriptedAutoLoadReply::ok(normal_response),
            ],
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([])),
                ScriptedAutoLoadReply::ok(serde_json::json!([])),
                ScriptedAutoLoadReply::ok(serde_json::json!([])),
            ],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 2;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;
        let instrument_id = fixture_yes_instrument_id();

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
            .expect("subscribe_quotes should queue auto-load");

        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() >= 6 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let queries = state.queries.lock().clone();
        assert_eq!(queries.len(), 6);

        for (index, query) in queries.iter().enumerate() {
            assert_eq!(query.condition_ids.as_deref(), Some(TEST_CONDITION_ID));
            assert_eq!(query.closed.as_deref(), (index % 2 == 1).then_some("true"));
        }

        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(state.market_payloads.lock().await.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_applies_open_closed_and_unknown_per_condition() {
        const OPEN_CONDITION: &str =
            "0x1111111111111111111111111111111111111111111111111111111111111111";
        const CLOSED_CONDITION: &str =
            "0x2222222222222222222222222222222222222222222222222222222222222222";
        const UNKNOWN_CONDITION: &str =
            "0x3333333333333333333333333333333333333333333333333333333333333333";
        const OPEN_TOKEN: &str =
            "11111111111111111111111111111111111111111111111111111111111111111";
        const CLOSED_TOKEN: &str =
            "22222222222222222222222222222222222222222222222222222222222222222";
        const UNKNOWN_TOKEN: &str =
            "33333333333333333333333333333333333333333333333333333333333333333";

        let open_market = gamma_market_fixture_for(
            OPEN_CONDITION,
            OPEN_TOKEN,
            "11111111111111111111111111111111111111111111111111111111111111112",
            false,
        );
        let closed_market = gamma_market_fixture_for(
            CLOSED_CONDITION,
            CLOSED_TOKEN,
            "22222222222222222222222222222222222222222222222222222222222222223",
            true,
        );

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([open_market])),
                ScriptedAutoLoadReply::ok(serde_json::json!([])),
            ],
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([closed_market])),
                ScriptedAutoLoadReply::ok(serde_json::json!([])),
            ],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 1;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;

        let open_id = fixture_instrument_id(OPEN_CONDITION, OPEN_TOKEN);
        let closed_id = fixture_instrument_id(CLOSED_CONDITION, CLOSED_TOKEN);
        let unknown_id = fixture_instrument_id(UNKNOWN_CONDITION, UNKNOWN_TOKEN);
        // Stage all misses before the auto-load task exists; a partial drain
        // would misalign the positional scripted replies.
        for instrument_id in [open_id, closed_id, unknown_id] {
            client.subscriptions.active_quote_subs.insert(instrument_id);
            client
                .subscriptions
                .pending_auto_loads
                .lock()
                .insert(instrument_id);
        }

        client.queue_pending_load(open_id);

        wait_until_async(
            || {
                let client = &client;
                let state = state.clone();
                async move {
                    state.queries.lock().len() == 4
                        && client.instruments.load().contains_key(&open_id)
                        && client
                            .subscriptions
                            .closed_condition_ids
                            .lock()
                            .contains(CLOSED_CONDITION)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let queries = state.queries.lock().clone();
        assert_eq!(queries.len(), 4);
        assert_eq!(queries[2].condition_ids.as_deref(), Some(UNKNOWN_CONDITION));
        assert_eq!(queries[2].closed, None);
        assert_eq!(queries[3].condition_ids.as_deref(), Some(UNKNOWN_CONDITION));
        assert_eq!(queries[3].closed.as_deref(), Some("true"));

        assert!(client.subscriptions.active_quote_subs.contains(&open_id));
        assert!(client.instruments.load().contains_key(&open_id));
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(OPEN_TOKEN))
        );

        assert!(!client.subscriptions.active_quote_subs.contains(&closed_id));
        assert!(!client.instruments.load().contains_key(&closed_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(CLOSED_TOKEN))
        );

        assert!(client.subscriptions.active_quote_subs.contains(&unknown_id));
        assert!(!client.instruments.load().contains_key(&unknown_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(UNKNOWN_TOKEN))
        );

        client
            .ws_client
            .disconnect()
            .await
            .expect("disconnect failed");
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_closed_probe_failure_preserves_open_condition() {
        const OPEN_CONDITION: &str =
            "0x4444444444444444444444444444444444444444444444444444444444444444";
        const UNKNOWN_CONDITION: &str =
            "0x5555555555555555555555555555555555555555555555555555555555555555";
        const OPEN_TOKEN: &str =
            "44444444444444444444444444444444444444444444444444444444444444444";
        const UNKNOWN_TOKEN: &str =
            "55555555555555555555555555555555555555555555555555555555555555555";

        let open_market = gamma_market_fixture_for(
            OPEN_CONDITION,
            OPEN_TOKEN,
            "44444444444444444444444444444444444444444444444444444444444444446",
            false,
        );

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([open_market]))],
            vec![ScriptedAutoLoadReply::failed(); 4],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 100;
        client.config.auto_load_max_retries = 0;

        let open_id = fixture_instrument_id(OPEN_CONDITION, OPEN_TOKEN);
        let unknown_id = fixture_instrument_id(UNKNOWN_CONDITION, UNKNOWN_TOKEN);
        for instrument_id in [open_id, unknown_id] {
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
                .expect("subscribe_quotes should queue auto-load");
        }

        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(15),
        )
        .await;

        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 5);
        assert!(state.closed_replies.lock().is_empty());

        assert!(client.subscriptions.active_quote_subs.contains(&open_id));
        assert!(client.instruments.load().contains_key(&open_id));
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(OPEN_TOKEN))
        );
        assert!(client.subscriptions.active_quote_subs.contains(&unknown_id));
        assert!(!client.instruments.load().contains_key(&unknown_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(UNKNOWN_TOKEN))
        );

        client
            .ws_client
            .disconnect()
            .await
            .expect("disconnect failed");
    }

    #[rstest]
    #[case::stale_open_completes_last(true)]
    #[case::closed_completes_last(false)]
    #[tokio::test]
    async fn auto_load_closed_wins_concurrent_completion_order(#[case] open_completes_last: bool) {
        const CONDITION: &str =
            "0x6666666666666666666666666666666666666666666666666666666666666666";
        const TOKEN: &str = "66666666666666666666666666666666666666666666666666666666666666666";
        let open_market = gamma_market_fixture_for(
            CONDITION,
            TOKEN,
            "66666666666666666666666666666666666666666666666666666666666666667",
            false,
        );
        let closed_market = gamma_market_fixture_for(
            CONDITION,
            TOKEN,
            "66666666666666666666666666666666666666666666666666666666666666667",
            true,
        );
        let release_last = Arc::new(tokio::sync::Semaphore::new(0));

        let (open_replies, closed_replies, queries_before_second_load) = if open_completes_last {
            (
                vec![
                    ScriptedAutoLoadReply::gated(
                        serde_json::json!([open_market]),
                        release_last.clone(),
                    ),
                    ScriptedAutoLoadReply::ok(serde_json::json!([])),
                ],
                vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                    closed_market
                ]))],
                1,
            )
        } else {
            (
                vec![
                    ScriptedAutoLoadReply::ok(serde_json::json!([])),
                    ScriptedAutoLoadReply::ok(serde_json::json!([open_market])),
                ],
                vec![ScriptedAutoLoadReply::gated(
                    serde_json::json!([closed_market]),
                    release_last.clone(),
                )],
                2,
            )
        };

        let state = ScriptedAutoLoadServerState::new(open_replies, closed_replies);
        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let gamma = gated_gamma_client(addr);
        let (mut client, mut data_rx) = create_test_client_with_gamma(addr, gamma, false);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_instrument_id(CONDITION, TOKEN);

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
            .expect("subscribe_quotes should queue auto-load");

        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() >= queries_before_second_load }
            },
            StdDuration::from_secs(5),
        )
        .await;

        client.queue_pending_load(instrument_id);

        wait_until_async(
            || async {
                if open_completes_last {
                    client
                        .subscriptions
                        .closed_condition_ids
                        .lock()
                        .contains(CONDITION)
                        && !client
                            .subscriptions
                            .active_quote_subs
                            .contains(&instrument_id)
                } else {
                    client
                        .instruments
                        .get_cloned(&instrument_id)
                        .is_some_and(|instrument| {
                            crate::filters::market_closed(&instrument) == Some(false)
                        })
                }
            },
            StdDuration::from_secs(5),
        )
        .await;

        release_last.add_permits(1);

        wait_until_async(
            || {
                let client = &client;
                async move {
                    client
                        .subscriptions
                        .closed_condition_ids
                        .lock()
                        .contains(CONDITION)
                        && !client
                            .subscriptions
                            .active_quote_subs
                            .contains(&instrument_id)
                        && !client.instruments.load().contains_key(&instrument_id)
                        && client.tasks.all_finished()
                }
            },
            StdDuration::from_secs(5),
        )
        .await;

        let closed_filters = if open_completes_last {
            [None, None, Some("true")]
        } else {
            [None, Some("true"), None]
        };

        let expected_queries = closed_filters.map(|closed| ExpiredAutoLoadQuery {
            condition_ids: Some(CONDITION.to_string()),
            closed: closed.map(str::to_string),
        });

        assert_eq!(state.queries.lock().as_slice(), expected_queries);
        assert_eq!(
            state.completed_replies.load(Ordering::SeqCst),
            expected_queries.len()
        );
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TOKEN))
        );
        assert!(
            !client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TOKEN))
        );
        let payloads = state.market_payloads.lock().await.clone();

        if open_completes_last {
            assert!(payloads.is_empty());
        }

        let published = std::iter::from_fn(|| data_rx.try_recv().ok())
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::Instrument(instrument))
                    if instrument.id() == instrument_id =>
                {
                    Some(crate::filters::market_closed(&instrument))
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        if open_completes_last {
            assert!(published.is_empty());
        } else {
            assert_eq!(published, vec![Some(false), Some(true)]);
        }
    }

    #[rstest]
    #[tokio::test]
    async fn remembered_closed_condition_rejects_later_subscription() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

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
            .expect("initial subscription should queue auto-load");

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&instrument_id)
                        && !client.instruments.load().contains_key(&instrument_id)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let query_count = state.queries.lock().len();

        let _ = client.subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(client.client_id),
            Some(*POLYMARKET_VENUE),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ));
        // Quiet period: a terminal resubscription must not enqueue a delayed auto-load.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(state.queries.lock().len(), query_count,);
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(state.market_payloads.lock().await.is_empty());
    }

    #[rstest]
    #[case::position_only(false)]
    #[case::position_and_resolution(true)]
    #[tokio::test]
    async fn closed_watchlisted_metadata_stays_retired_on_resubscribe(
        #[case] resolution_intents: bool,
    ) {
        let closed_market = gamma_market_future_closed_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                closed_market.clone()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) =
            create_test_client_with_new_markets(addr, resolution_intents);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let instruments = instruments_from_gamma_fixture(closed_market);
        let instrument = instruments
            .iter()
            .find(|instrument| instrument.id() == fixture_yes_instrument_id())
            .expect("Yes instrument");
        let sibling = instruments
            .iter()
            .find(|instrument| instrument.id() == fixture_no_instrument_id())
            .expect("No instrument");
        let instrument_id = instrument.id();
        let sibling_id = sibling.id();

        for (instrument, position_id) in [
            (instrument, "P-CLOSED-WATCH-YES"),
            (sibling, "P-CLOSED-WATCH-NO"),
        ] {
            cache_instrument_unchecked(
                &client.instruments,
                &client.subscriptions.token_meta,
                instrument,
            );
            upsert_resolve_watch_entry_from_instrument(
                &client.resolve_poll_watchlist,
                instrument,
                PositionId::new(position_id),
            );
        }

        if resolution_intents {
            client
                .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                    instrument_id,
                    Some(client.client_id),
                    Some(*POLYMARKET_VENUE),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("status intent");
            client
                .subscribe_instrument_close(SubscribeInstrumentClose::new(
                    sibling_id,
                    Some(client.client_id),
                    Some(*POLYMARKET_VENUE),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("close intent");
            wait_until_async(
                || {
                    let client = &client;
                    async move {
                        client
                            .subscriptions
                            .ws_open_tokens
                            .contains(&Ustr::from(TEST_TOKEN_ID_YES))
                            && client
                                .subscriptions
                                .ws_open_tokens
                                .contains(&Ustr::from(TEST_TOKEN_ID_NO))
                    }
                },
                StdDuration::from_secs(3),
            )
            .await;
        }

        for id in [instrument_id, sibling_id] {
            client.subscriptions.active_quote_subs.insert(id);
            client.subscriptions.active_delta_subs.insert(id);
            client.subscriptions.active_trade_subs.insert(id);
            client
                .subscriptions
                .book_sync
                .request_recovery_if_subscribed(
                    &client.subscriptions.active_delta_subs,
                    id,
                    Instant::now(),
                );
            client
                .subscriptions
                .order_books
                .insert(id, OrderBook::new(id, BookType::L2_MBP));
            client.subscriptions.last_quotes.insert(
                id,
                QuoteTick::new(
                    id,
                    Price::from("0.41"),
                    Price::from("0.59"),
                    Quantity::from("3"),
                    Quantity::from("5"),
                    UnixNanos::from(7),
                    UnixNanos::from(11),
                ),
            );
        }

        client.queue_pending_load(instrument_id);

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&instrument_id)
                        && !client.subscriptions.active_quote_subs.contains(&sibling_id)
                        && client.subscriptions.token_meta.is_empty()
                        && client.subscriptions.order_books.is_empty()
                        && client.subscriptions.last_quotes.is_empty()
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(client.instruments.load().contains_key(&sibling_id));
        assert!(
            client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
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
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_NO))
        );
        assert!(!client.subscriptions.active_delta_subs.contains(&sibling_id));
        assert!(!client.subscriptions.active_trade_subs.contains(&sibling_id));

        assert_eq!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id),
            resolution_intents
        );
        assert_eq!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&sibling_id),
            resolution_intents
        );
        let watch = client
            .resolve_poll_watchlist
            .read()
            .get(&TEST_CONDITION_ID.to_string())
            .cloned()
            .expect("retained settlement watch");
        assert_eq!(watch.tracked.len(), 2);

        for (token, id, position) in [
            (TEST_TOKEN_ID_YES, instrument_id, "P-CLOSED-WATCH-YES"),
            (TEST_TOKEN_ID_NO, sibling_id, "P-CLOSED-WATCH-NO"),
        ] {
            let tracked = &watch.tracked[token];
            assert_eq!(tracked.instrument_id, id);
            assert_eq!(tracked.has_data_subscription, resolution_intents);
            assert_eq!(
                tracked.open_position_ids,
                AHashSet::from_iter([PositionId::new(position)])
            );
            assert_eq!(
                client
                    .subscriptions
                    .ws_open_tokens
                    .contains(&Ustr::from(token)),
                resolution_intents
            );
            assert!(!client.subscriptions.active_quote_subs.contains(&id));
            assert!(!client.subscriptions.active_delta_subs.contains(&id));
            assert!(!client.subscriptions.active_trade_subs.contains(&id));
            assert!(
                !client
                    .subscriptions
                    .token_meta
                    .contains_key(&Ustr::from(token))
            );
            assert!(!client.subscriptions.order_books.contains_key(&id));
            assert!(!client.subscriptions.last_quotes.contains_key(&id));
            assert!(!client.subscriptions.book_sync.book_gated(id));
            assert!(!client.subscriptions.pending_auto_loads.lock().contains(&id));
        }

        let events: Vec<_> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert_eq!(count_instrument_close_events(&events), 0);

        let query_count = state.queries.lock().len();

        for instrument_id in [instrument_id, sibling_id] {
            let _ = client.subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ));
        }

        // Quiet period: retained settlement metadata must not trigger a delayed live reload.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(state.queries.lock().len(), query_count,);
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(client.instruments.load().contains_key(&sibling_id));
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.subscriptions.active_quote_subs.contains(&sibling_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_NO))
        );
        assert_eq!(
            client.subscriptions.ws_open_tokens.len(),
            if resolution_intents { 2 } else { 0 }
        );
    }

    #[rstest]
    #[case::closed_probe_failure(false)]
    #[case::normal_query_failure(true)]
    #[tokio::test]
    async fn auto_load_successful_chunks_survive_failed_chunk(#[case] normal_query_failure: bool) {
        const FIRST_CONDITION: &str =
            "0x0000000000000000000000000000000000000000000000000000000000000001";
        const LAST_CONDITION: &str =
            "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        const FIRST_TOKEN: &str =
            "77777777777777777777777777777777777777777777777777777777777777777";
        const LAST_TOKEN: &str =
            "88888888888888888888888888888888888888888888888888888888888888888";
        let first_market = gamma_market_fixture_for(
            FIRST_CONDITION,
            FIRST_TOKEN,
            "77777777777777777777777777777777777777777777777777777777777777778",
            false,
        );
        let last_market = gamma_market_fixture_for(
            LAST_CONDITION,
            LAST_TOKEN,
            "88888888888888888888888888888888888888888888888888888888888888889",
            false,
        );
        let mut open_replies = vec![ScriptedAutoLoadReply::ok(serde_json::json!([first_market]))];
        let closed_replies = if normal_query_failure {
            open_replies.extend(vec![ScriptedAutoLoadReply::failed(); 4]);
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))]
        } else {
            open_replies.push(ScriptedAutoLoadReply::ok(serde_json::json!([last_market])));
            vec![ScriptedAutoLoadReply::failed(); 4]
        };

        let state = ScriptedAutoLoadServerState::new(open_replies, closed_replies);
        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let first_id = fixture_instrument_id(FIRST_CONDITION, FIRST_TOKEN);
        let last_id = fixture_instrument_id(LAST_CONDITION, LAST_TOKEN);
        let mut instrument_ids = vec![first_id, last_id];

        for index in 2..=100 {
            let condition_id = format!("0x{index:064x}");
            let token_id = (9_000_000_u64 + index).to_string();
            instrument_ids.push(fixture_instrument_id(&condition_id, &token_id));
        }

        // Stage all misses before the auto-load task exists; a partial drain
        // would misalign the positional scripted replies.
        for instrument_id in instrument_ids {
            client.subscriptions.active_quote_subs.insert(instrument_id);
            client
                .subscriptions
                .pending_auto_loads
                .lock()
                .insert(instrument_id);
        }

        client.queue_pending_load(first_id);

        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(15),
        )
        .await;

        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 6);
        assert!(state.open_replies.lock().is_empty());
        assert!(state.closed_replies.lock().is_empty());
        assert!(client.instruments.load().contains_key(&first_id));
        assert!(client.subscriptions.active_quote_subs.contains(&first_id));
        assert!(client.subscriptions.active_quote_subs.contains(&last_id));
        assert_eq!(
            client.instruments.load().contains_key(&last_id),
            !normal_query_failure
        );

        client
            .ws_client
            .disconnect()
            .await
            .expect("disconnect failed");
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

    fn level(price: &str, size: &str) -> PolymarketBookLevel {
        PolymarketBookLevel {
            price: price.to_string(),
            size: size.to_string(),
        }
    }

    fn make_snapshot(market: &str, asset_id: &str, prices: &[(&str, &str)]) -> MarketWsMessage {
        let mid = prices.len() / 2;
        let bids = prices[..mid].iter().map(|(p, s)| level(p, s)).collect();
        let asks = prices[mid..].iter().map(|(p, s)| level(p, s)).collect();
        MarketWsMessage::Book(PolymarketBookSnapshot {
            market: Ustr::from(market),
            asset_id: Ustr::from(asset_id),
            bids,
            asks,
            timestamp: "1700000000000".to_string(),
            hash: None,
            epoch: None,
            seq: None,
            min_order_size: None,
            tick_size: None,
            neg_risk: None,
            last_trade_price: None,
            version: None,
        })
    }

    fn make_tick_change(market: &str, asset_id: &str, old: &str, new: &str) -> MarketWsMessage {
        make_tick_change_at(market, asset_id, old, new, "1700000001000")
    }

    fn make_tick_change_at(
        market: &str,
        asset_id: &str,
        old: &str,
        new: &str,
        timestamp: &str,
    ) -> MarketWsMessage {
        MarketWsMessage::TickSizeChange(PolymarketTickSizeChange {
            market: Ustr::from(market),
            asset_id: Ustr::from(asset_id),
            new_tick_size: new.to_string(),
            old_tick_size: old.to_string(),
            timestamp: timestamp.to_string(),
        })
    }

    fn make_price_change(market: &str, asset_id: &str, price: &str, size: &str) -> MarketWsMessage {
        MarketWsMessage::PriceChange(PolymarketQuotes {
            market: Ustr::from(market),
            price_changes: vec![PolymarketQuote {
                asset_id: Ustr::from(asset_id),
                price: price.to_string(),
                side: PolymarketOrderSide::Buy,
                size: size.to_string(),
                hash: String::new(),
                epoch: None,
                seq: None,
                best_bid: None,
                best_ask: None,
            }],
            timestamp: "1700000002000".to_string(),
        })
    }

    fn make_best_bid_ask(
        market: &str,
        asset_id: &str,
        best_bid: &str,
        best_ask: &str,
    ) -> MarketWsMessage {
        MarketWsMessage::BestBidAsk(PolymarketBestBidAsk {
            market: Ustr::from(market),
            asset_id: Ustr::from(asset_id),
            best_bid: best_bid.to_string(),
            best_ask: best_ask.to_string(),
            spread: String::new(),
            timestamp: "1700000003000".to_string(),
        })
    }

    fn emitted_quotes(
        data_rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) -> Vec<QuoteTick> {
        std::iter::from_fn(|| data_rx.try_recv().ok())
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::Quote(quote)) => Some(quote),
                _ => None,
            })
            .collect()
    }

    fn resolution_context(
        asset_id: &str,
    ) -> (
        TestWsContext,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        InstrumentId,
    ) {
        let (ctx, data_rx) = make_ws_ctx();
        let instrument = seed_resolution_instrument(&ctx, asset_id, UnixNanos::from(u64::MAX));
        let instrument_id = instrument.id();
        ctx.subscriptions.active_quote_subs.insert(instrument_id);
        (ctx, data_rx, instrument_id)
    }

    fn seed_resolution_instrument(
        ctx: &WsMessageContext,
        asset_id: &str,
        expiration_ns: UnixNanos,
    ) -> InstrumentAny {
        let mut instrument = stub_instrument(asset_id, Price::from("0.01"), Quantity::from("0.01"));

        let InstrumentAny::BinaryOption(binary) = &mut instrument else {
            unreachable!()
        };

        binary.id = InstrumentId::from(format!("0xCOND-BTC-{asset_id}.POLYMARKET").as_str());
        binary.expiration_ns = expiration_ns;
        binary.info = Some(Params::new(IndexMap::from([
            ("market_version".into(), serde_json::json!("v1")),
            ("condition_id".into(), serde_json::json!("0xCOND-BTC")),
        ])));
        cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &instrument);
        instrument
    }

    fn quote_context(
        asset_id: &str,
    ) -> (
        TestWsContext,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        InstrumentId,
    ) {
        let (ctx, data_rx) = make_ws_ctx();
        let instrument =
            seed_instrument(&ctx, asset_id, Price::from("0.01"), Quantity::from("0.01"));
        let instrument_id = instrument.id();
        ctx.subscriptions.active_quote_subs.insert(instrument_id);
        (ctx, data_rx, instrument_id)
    }

    #[rstest]
    fn best_bid_ask_emits_quote_sized_from_local_book() {
        let asset_id = "0xTOKEN_BBA1";
        let market = "0xMARKET";
        let (mut ctx, mut data_rx, instrument_id) = quote_context(asset_id);
        ctx.compute_effective_deltas = true;
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        handle_market_message(
            make_snapshot(
                market,
                asset_id,
                &[
                    ("0.49", "100"),
                    ("0.50", "200"),
                    ("0.53", "400"),
                    ("0.52", "300"),
                ],
            ),
            &ctx,
        );
        handle_market_message(make_price_change(market, asset_id, "0.51", "50"), &ctx);

        while data_rx.try_recv().is_ok() {}

        handle_market_message(make_best_bid_ask(market, asset_id, "0.51", "0.52"), &ctx);

        let quotes = emitted_quotes(&mut data_rx);
        assert_eq!(quotes.len(), 1, "expected one quote, found: {quotes:?}");
        let quote = quotes[0];
        assert_eq!(quote.instrument_id, instrument_id);
        assert_eq!(quote.bid_price, Price::from("0.51"));
        assert_eq!(quote.ask_price, Price::from("0.52"));
        assert_eq!(quote.bid_size, Quantity::from("50.00"));
        assert_eq!(quote.ask_size, Quantity::from("300.00"));
        assert_eq!(
            quote.ts_event,
            UnixNanos::from(1_700_000_003_000_000_000_u64),
        );
        assert_eq!(
            ctx.subscriptions
                .last_quotes
                .get(&instrument_id)
                .map(|stored| *stored),
            Some(quote),
        );
    }

    #[rstest]
    fn best_bid_ask_without_local_book_carries_matching_last_quote_size() {
        let asset_id = "0xTOKEN_BBA2";
        let market = "0xMARKET";
        let (ctx, mut data_rx, instrument_id) = quote_context(asset_id);
        ctx.subscriptions.last_quotes.insert(
            instrument_id,
            QuoteTick::new(
                instrument_id,
                Price::from("0.49"),
                Price::from("0.51"),
                Quantity::from("100.00"),
                Quantity::from("75.00"),
                UnixNanos::from(1_700_000_002_000_000_000_u64),
                UnixNanos::default(),
            ),
        );

        handle_market_message(make_best_bid_ask(market, asset_id, "0.49", "0.52"), &ctx);

        let quotes = emitted_quotes(&mut data_rx);
        assert_eq!(quotes.len(), 1, "expected one quote, found: {quotes:?}");
        let quote = quotes[0];
        assert_eq!(quote.instrument_id, instrument_id);
        assert_eq!(quote.bid_price, Price::from("0.49"));
        assert_eq!(quote.ask_price, Price::from("0.52"));
        assert_eq!(quote.bid_size, Quantity::from("100.00"));
        assert_eq!(quote.ask_size, Quantity::from("0.00"));
        assert_eq!(
            quote.ts_event,
            UnixNanos::from(1_700_000_003_000_000_000_u64),
        );
    }

    #[rstest]
    fn best_bid_ask_uses_last_quote_while_snapshot_pending() {
        let asset_id = "0xTOKEN_BBA3";
        let market = "0xMARKET";
        let (mut ctx, mut data_rx, instrument_id) = quote_context(asset_id);
        ctx.compute_effective_deltas = true;
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        handle_market_message(
            make_snapshot(
                market,
                asset_id,
                &[
                    ("0.49", "100"),
                    ("0.50", "200"),
                    ("0.53", "400"),
                    ("0.52", "300"),
                ],
            ),
            &ctx,
        );
        ctx.subscriptions.book_sync.request_recovery_if_subscribed(
            &ctx.subscriptions.active_delta_subs,
            instrument_id,
            Instant::now(),
        );
        ctx.subscriptions.last_quotes.insert(
            instrument_id,
            QuoteTick::new(
                instrument_id,
                Price::from("0.50"),
                Price::from("0.51"),
                Quantity::from("12.00"),
                Quantity::from("13.00"),
                UnixNanos::from(1_700_000_002_000_000_000_u64),
                UnixNanos::default(),
            ),
        );

        while data_rx.try_recv().is_ok() {}

        handle_market_message(make_best_bid_ask(market, asset_id, "0.50", "0.52"), &ctx);

        let quotes = emitted_quotes(&mut data_rx);
        assert_eq!(quotes.len(), 1, "expected one quote, found: {quotes:?}");
        assert_eq!(quotes[0].bid_size, Quantity::from("12.00"));
        assert_eq!(quotes[0].ask_size, Quantity::from("0.00"));
    }

    #[rstest]
    fn best_bid_ask_older_than_local_book_is_ignored() {
        let asset_id = "0xTOKEN_BBA8";
        let market = "0xMARKET";
        let (mut ctx, mut data_rx, instrument_id) = quote_context(asset_id);
        ctx.compute_effective_deltas = true;
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        handle_market_message(
            make_snapshot(
                market,
                asset_id,
                &[
                    ("0.49", "100"),
                    ("0.50", "200"),
                    ("0.53", "400"),
                    ("0.52", "300"),
                ],
            ),
            &ctx,
        );
        ctx.subscriptions
            .order_books
            .get_mut(&instrument_id)
            .unwrap()
            .ts_last = UnixNanos::from(1_700_000_004_000_000_000_u64);

        let last_quote = QuoteTick::new(
            instrument_id,
            Price::from("0.50"),
            Price::from("0.51"),
            Quantity::from("12.00"),
            Quantity::from("13.00"),
            UnixNanos::from(1_700_000_002_000_000_000_u64),
            UnixNanos::default(),
        );

        ctx.subscriptions
            .last_quotes
            .insert(instrument_id, last_quote);

        while data_rx.try_recv().is_ok() {}

        handle_market_message(make_best_bid_ask(market, asset_id, "0.50", "0.52"), &ctx);

        assert!(emitted_quotes(&mut data_rx).is_empty());
        assert_eq!(
            ctx.subscriptions
                .last_quotes
                .get(&instrument_id)
                .map(|stored| *stored),
            Some(last_quote),
        );
    }

    #[rstest]
    #[case::valid(None)]
    #[case::invalid_hash(Some("invalid"))]
    fn stale_snapshot_is_ignored_before_book_and_quote_paths(
        #[case] hash: Option<&str>,
        #[values(false, true)] compute_effective_deltas: bool,
    ) {
        let asset_id = "0xTOKEN_BBA_STALE_BOOK";
        let market = "0xMARKET";
        let (mut ctx, mut data_rx, instrument_id) = quote_context(asset_id);
        ctx.compute_effective_deltas = compute_effective_deltas;
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        handle_market_message(
            make_snapshot(
                market,
                asset_id,
                &[
                    ("0.49", "100"),
                    ("0.50", "200"),
                    ("0.53", "400"),
                    ("0.52", "300"),
                ],
            ),
            &ctx,
        );
        handle_market_message(make_price_change(market, asset_id, "0.51", "50"), &ctx);

        while data_rx.try_recv().is_ok() {}

        let mut stale = make_snapshot(
            market,
            asset_id,
            &[("0.48", "20"), ("0.51", "5"), ("0.52", "6"), ("0.54", "12")],
        );

        let MarketWsMessage::Book(snapshot) = &mut stale else {
            unreachable!("make_snapshot must return a book message");
        };

        snapshot.hash = hash.map(str::to_string);
        handle_market_message(stale, &ctx);
        assert!(
            data_rx.try_recv().is_err(),
            "stale snapshot must not emit book or quote data",
        );
        assert!(
            !ctx.subscriptions.book_sync.book_gated(instrument_id),
            "stale snapshot must not gate later book data",
        );

        handle_market_message(make_best_bid_ask(market, asset_id, "0.51", "0.52"), &ctx);

        let quotes = emitted_quotes(&mut data_rx);
        assert_eq!(quotes.len(), 1, "expected one quote, found: {quotes:?}");
        assert_eq!(quotes[0].bid_price, Price::from("0.51"));
        assert_eq!(quotes[0].ask_price, Price::from("0.52"));

        let bid_size = if compute_effective_deltas {
            Quantity::from("50.00")
        } else {
            Quantity::from("0.00")
        };

        assert_eq!(quotes[0].bid_size, bid_size);
        assert_eq!(quotes[0].ask_size, Quantity::from("300.00"));

        let book = ctx.subscriptions.order_books.get(&instrument_id).unwrap();
        assert_eq!(book.best_bid_price(), Some(Price::from("0.51")));
        assert_eq!(book.best_bid_size(), Some(Quantity::from("50.00")));
        assert_eq!(book.best_ask_price(), Some(Price::from("0.52")));
        assert_eq!(book.best_ask_size(), Some(Quantity::from("300.00")));
        assert_eq!(book.ts_last, UnixNanos::from(1_700_000_002_000_000_000_u64),);
    }

    #[rstest]
    fn stale_price_change_is_ignored_before_book_and_quote_paths() {
        let asset_id = "0xTOKEN_BBA_STALE_CHANGE";
        let market = "0xMARKET";
        let (mut ctx, mut data_rx, instrument_id) = quote_context(asset_id);
        ctx.compute_effective_deltas = true;
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        handle_market_message(
            make_snapshot(
                market,
                asset_id,
                &[
                    ("0.49", "100"),
                    ("0.50", "200"),
                    ("0.53", "400"),
                    ("0.52", "300"),
                ],
            ),
            &ctx,
        );
        handle_market_message(
            MarketWsMessage::PriceChange(PolymarketQuotes {
                market: Ustr::from(market),
                price_changes: vec![PolymarketQuote {
                    asset_id: Ustr::from(asset_id),
                    price: "0.51".to_string(),
                    side: PolymarketOrderSide::Buy,
                    size: "50".to_string(),
                    hash: String::new(),
                    epoch: None,
                    seq: None,
                    best_bid: Some("0.51".to_string()),
                    best_ask: Some("0.52".to_string()),
                }],
                timestamp: "1700000002000".to_string(),
            }),
            &ctx,
        );

        while data_rx.try_recv().is_ok() {}

        handle_market_message(
            MarketWsMessage::PriceChange(PolymarketQuotes {
                market: Ustr::from(market),
                price_changes: vec![PolymarketQuote {
                    asset_id: Ustr::from(asset_id),
                    price: "0.51".to_string(),
                    side: PolymarketOrderSide::Buy,
                    size: "5".to_string(),
                    hash: String::new(),
                    epoch: None,
                    seq: None,
                    best_bid: Some("0.51".to_string()),
                    best_ask: Some("0.52".to_string()),
                }],
                timestamp: "1700000001000".to_string(),
            }),
            &ctx,
        );

        assert!(
            data_rx.try_recv().is_err(),
            "stale price change must not emit book or quote data",
        );

        handle_market_message(make_best_bid_ask(market, asset_id, "0.51", "0.52"), &ctx);
        assert!(
            emitted_quotes(&mut data_rx).is_empty(),
            "unchanged BBA must not expose stale book sizes",
        );

        let book = ctx.subscriptions.order_books.get(&instrument_id).unwrap();
        assert_eq!(book.best_bid_price(), Some(Price::from("0.51")));
        assert_eq!(book.best_bid_size(), Some(Quantity::from("50.00")));
        assert_eq!(book.best_ask_price(), Some(Price::from("0.52")));
        assert_eq!(book.best_ask_size(), Some(Quantity::from("300.00")));
        assert_eq!(book.ts_last, UnixNanos::from(1_700_000_002_000_000_000_u64),);
    }

    #[rstest]
    fn best_bid_ask_older_than_last_quote_is_ignored() {
        let asset_id = "0xTOKEN_BBA4";
        let market = "0xMARKET";
        let (ctx, mut data_rx, instrument_id) = quote_context(asset_id);

        let latest = QuoteTick::new(
            instrument_id,
            Price::from("0.49"),
            Price::from("0.51"),
            Quantity::from("100.00"),
            Quantity::from("75.00"),
            UnixNanos::from(1_700_000_004_000_000_000_u64),
            UnixNanos::default(),
        );

        ctx.subscriptions.last_quotes.insert(instrument_id, latest);

        handle_market_message(make_best_bid_ask(market, asset_id, "0.50", "0.52"), &ctx);

        assert!(emitted_quotes(&mut data_rx).is_empty());
        assert_eq!(
            ctx.subscriptions
                .last_quotes
                .get(&instrument_id)
                .map(|stored| *stored),
            Some(latest),
        );
    }

    #[derive(Clone, Copy)]
    enum StaleQuoteSource {
        Snapshot,
        PriceChange,
    }

    #[rstest]
    #[case::snapshot(StaleQuoteSource::Snapshot)]
    #[case::price_change(StaleQuoteSource::PriceChange)]
    fn quote_source_older_than_unchanged_quote_is_ignored(
        #[case] source: StaleQuoteSource,
        #[values(StaleQuoteSource::Snapshot, StaleQuoteSource::PriceChange)]
        unchanged_source: StaleQuoteSource,
    ) {
        let asset_id = "0xTOKEN_QUOTE_STALE";
        let market = "0xMARKET";
        let (ctx, mut data_rx, instrument_id) = quote_context(asset_id);
        let initial = make_snapshot(market, asset_id, &[("0.50", "10"), ("0.52", "8")]);
        handle_market_message(initial.clone(), &ctx);
        let first = emitted_quotes(&mut data_rx)
            .into_iter()
            .next()
            .expect("snapshot should emit a quote");

        let unchanged = match unchanged_source {
            StaleQuoteSource::Snapshot => {
                let MarketWsMessage::Book(mut snapshot) = initial else {
                    unreachable!("make_snapshot must return a book message");
                };

                snapshot.timestamp = "1700000003000".to_string();
                MarketWsMessage::Book(snapshot)
            }
            StaleQuoteSource::PriceChange => MarketWsMessage::PriceChange(PolymarketQuotes {
                market: Ustr::from(market),
                price_changes: vec![PolymarketQuote {
                    asset_id: Ustr::from(asset_id),
                    price: "0.50".to_string(),
                    side: PolymarketOrderSide::Buy,
                    size: "10".to_string(),
                    hash: String::new(),
                    epoch: None,
                    seq: None,
                    best_bid: Some("0.50".to_string()),
                    best_ask: Some("0.52".to_string()),
                }],
                timestamp: "1700000003000".to_string(),
            }),
        };

        handle_market_message(unchanged, &ctx);
        let latest = *ctx.subscriptions.last_quotes.get(&instrument_id).unwrap();
        assert!(emitted_quotes(&mut data_rx).is_empty());
        assert_eq!(
            latest.ts_event,
            UnixNanos::from(1_700_000_003_000_000_000_u64)
        );
        assert_eq!(latest.bid_price, first.bid_price);
        assert_eq!(latest.ask_price, first.ask_price);
        assert_eq!(latest.bid_size, first.bid_size);
        assert_eq!(latest.ask_size, first.ask_size);

        let stale = match source {
            StaleQuoteSource::Snapshot => {
                let MarketWsMessage::Book(mut snapshot) = make_snapshot(
                    market,
                    asset_id,
                    &[
                        ("0.48", "20"),
                        ("0.49", "10"),
                        ("0.51", "8"),
                        ("0.53", "12"),
                    ],
                ) else {
                    unreachable!("make_snapshot must return a book message");
                };

                snapshot.timestamp = "1700000002000".to_string();
                MarketWsMessage::Book(snapshot)
            }
            StaleQuoteSource::PriceChange => MarketWsMessage::PriceChange(PolymarketQuotes {
                market: Ustr::from(market),
                price_changes: vec![PolymarketQuote {
                    asset_id: Ustr::from(asset_id),
                    price: "0.49".to_string(),
                    side: PolymarketOrderSide::Buy,
                    size: "10".to_string(),
                    hash: String::new(),
                    epoch: None,
                    seq: None,
                    best_bid: Some("0.49".to_string()),
                    best_ask: Some("0.51".to_string()),
                }],
                timestamp: "1700000002000".to_string(),
            }),
        };

        handle_market_message(stale, &ctx);

        assert!(emitted_quotes(&mut data_rx).is_empty());
        assert_eq!(
            ctx.subscriptions
                .last_quotes
                .get(&instrument_id)
                .map(|stored| *stored),
            Some(latest),
        );
    }

    #[rstest]
    fn best_bid_ask_unchanged_quote_is_not_re_emitted() {
        let asset_id = "0xTOKEN_BBA5";
        let market = "0xMARKET";
        let (ctx, mut data_rx, instrument_id) = quote_context(asset_id);
        ctx.subscriptions.last_quotes.insert(
            instrument_id,
            QuoteTick::new(
                instrument_id,
                Price::from("0.49"),
                Price::from("0.51"),
                Quantity::from("100.00"),
                Quantity::from("75.00"),
                UnixNanos::from(1_700_000_002_000_000_000_u64),
                UnixNanos::default(),
            ),
        );

        handle_market_message(make_best_bid_ask(market, asset_id, "0.49", "0.51"), &ctx);

        assert!(emitted_quotes(&mut data_rx).is_empty());
        assert_eq!(
            ctx.subscriptions
                .last_quotes
                .get(&instrument_id)
                .unwrap()
                .ts_event,
            UnixNanos::from(1_700_000_002_000_000_000_u64)
        );
    }

    #[rstest]
    fn unchanged_quote_preserves_timestamp_ordering() {
        let (ctx, mut data_rx, instrument_id) = quote_context("0xTOKEN_QUOTE_ORDERING");

        let first = QuoteTick::new(
            instrument_id,
            Price::from("0.49"),
            Price::from("0.51"),
            Quantity::from("100.00"),
            Quantity::from("75.00"),
            UnixNanos::from(1),
            UnixNanos::from(101),
        );

        let unchanged = QuoteTick {
            ts_event: UnixNanos::from(3),
            ts_init: UnixNanos::from(103),
            ..first
        };

        let older = QuoteTick {
            bid_price: Price::from("0.48"),
            ts_event: UnixNanos::from(2),
            ts_init: UnixNanos::from(102),
            ..first
        };

        let equal = QuoteTick {
            ask_size: Quantity::from("76.00"),
            ts_init: UnixNanos::from(104),
            ..unchanged
        };

        let newer = QuoteTick {
            bid_size: Quantity::from("101.00"),
            ts_event: UnixNanos::from(4),
            ts_init: UnixNanos::from(105),
            ..equal
        };

        emit_quote_if_changed(&ctx, instrument_id, first, true);
        emit_quote_if_changed(&ctx, instrument_id, unchanged, true);
        assert_eq!(
            ctx.subscriptions
                .last_quotes
                .get(&instrument_id)
                .map(|quote| *quote),
            Some(unchanged)
        );

        emit_quote_if_changed(&ctx, instrument_id, older, true);
        assert_eq!(
            ctx.subscriptions
                .last_quotes
                .get(&instrument_id)
                .map(|quote| *quote),
            Some(unchanged)
        );
        emit_quote_if_changed(&ctx, instrument_id, equal, true);
        emit_quote_if_changed(&ctx, instrument_id, newer, true);

        assert_eq!(emitted_quotes(&mut data_rx), vec![first, equal, newer]);
        assert_eq!(
            ctx.subscriptions
                .last_quotes
                .get(&instrument_id)
                .map(|quote| *quote),
            Some(newer)
        );
    }

    #[rstest]
    fn unchanged_best_bid_ask_preserves_size_updates(
        #[values(false, true)] effective: bool,
        #[values(false, true)] subscribe_book: bool,
    ) {
        let asset_id = "0xTOKEN_BBA_SIZE_ORDERING";
        let market = "0xMARKET";
        let ts_size = "1786179143001";
        let (mut ctx, mut data_rx, instrument_id) = quote_context(asset_id);
        ctx.compute_effective_deltas = effective;
        if subscribe_book {
            ctx.subscriptions.active_delta_subs.insert(instrument_id);
        }

        let MarketWsMessage::Book(mut snapshot) = make_snapshot(
            market,
            asset_id,
            &[("0.72", "23048.14"), ("0.73", "46394.26")],
        ) else {
            unreachable!("make_snapshot must return a book message");
        };

        snapshot.timestamp = "1786179125000".to_string();
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        let initial = emitted_quotes(&mut data_rx);
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].bid_size, Quantity::from("23048.14"));

        let MarketWsMessage::BestBidAsk(mut bba) =
            make_best_bid_ask(market, asset_id, "0.72", "0.73")
        else {
            unreachable!("make_best_bid_ask must return a best bid/ask message");
        };

        bba.timestamp = "1786179143002".to_string();
        handle_market_message(MarketWsMessage::BestBidAsk(bba), &ctx);
        assert!(emitted_quotes(&mut data_rx).is_empty());
        assert_eq!(
            ctx.subscriptions
                .last_quotes
                .get(&instrument_id)
                .map(|quote| *quote),
            Some(initial[0])
        );

        handle_market_message(
            MarketWsMessage::PriceChange(PolymarketQuotes {
                market: Ustr::from(market),
                price_changes: vec![PolymarketQuote {
                    asset_id: Ustr::from(asset_id),
                    price: "0.72".to_string(),
                    side: PolymarketOrderSide::Buy,
                    size: "22998.14".to_string(),
                    hash: String::new(),
                    epoch: None,
                    seq: None,
                    best_bid: Some("0.72".to_string()),
                    best_ask: Some("0.73".to_string()),
                }],
                timestamp: ts_size.to_string(),
            }),
            &ctx,
        );

        let updates = emitted_quotes(&mut data_rx);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].instrument_id, instrument_id);
        assert_eq!(updates[0].bid_price, Price::from("0.72"));
        assert_eq!(updates[0].ask_price, Price::from("0.73"));
        assert_eq!(updates[0].bid_size, Quantity::from("22998.14"));
        assert_eq!(updates[0].ask_size, Quantity::from("46394.26"));
        assert_eq!(
            updates[0].ts_event,
            UnixNanos::from(1_786_179_143_001_000_000_u64)
        );
        assert_eq!(
            ctx.subscriptions
                .last_quotes
                .get(&instrument_id)
                .map(|quote| *quote),
            Some(updates[0])
        );

        snapshot.timestamp = ts_size.to_string();
        snapshot.bids[0].size = "22998.14".to_string();
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        assert!(emitted_quotes(&mut data_rx).is_empty());

        if subscribe_book {
            assert_eq!(
                ctx.subscriptions
                    .order_books
                    .get(&instrument_id)
                    .unwrap()
                    .best_bid_size(),
                Some(Quantity::from("22998.14"))
            );
        }
    }

    #[rstest]
    fn best_bid_ask_missing_side_drops_by_default() {
        let asset_id = "0xTOKEN_BBA6";
        let market = "0xMARKET";
        let (ctx, mut data_rx, _) = quote_context(asset_id);

        handle_market_message(make_best_bid_ask(market, asset_id, "0.50", "1"), &ctx);

        assert!(emitted_quotes(&mut data_rx).is_empty());
    }

    #[rstest]
    fn best_bid_ask_without_quote_subscription_is_ignored() {
        let asset_id = "0xTOKEN_BBA7";
        let market = "0xMARKET";
        let (ctx, mut data_rx) = make_ws_ctx();
        seed_instrument(&ctx, asset_id, Price::from("0.01"), Quantity::from("0.01"));

        handle_market_message(make_best_bid_ask(market, asset_id, "0.50", "0.52"), &ctx);

        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    fn best_bid_ask_for_terminal_condition_is_ignored() {
        let asset_id = "0xCONDITION-token";
        let market = "0xCONDITION";
        let (ctx, mut data_rx, instrument_id) = quote_context(asset_id);
        ctx.subscriptions
            .closed_condition_ids
            .lock()
            .insert(market.to_string());

        handle_market_message(make_best_bid_ask(market, asset_id, "0.50", "0.52"), &ctx);

        assert!(emitted_quotes(&mut data_rx).is_empty());
        assert!(!ctx.subscriptions.last_quotes.contains_key(&instrument_id));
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
    fn pending_drops_price_change_until_snapshot(
        #[values("", "different")] hash: &str,
        #[values(None, Some("snapshot"))] snapshot_hash: Option<&str>,
        #[values(false, true)] effective: bool,
    ) {
        let asset_id_str = "0xTOKEN2";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = effective;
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

        let mut pc = make_price_change(market, asset_id_str, "0.50", "20");
        if let MarketWsMessage::PriceChange(change) = &mut pc {
            change.price_changes[0].hash = hash.to_string();
        }

        handle_market_message(pc, &ctx);

        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));
        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert!(
            events.is_empty(),
            "price_change while pending must not emit any events: {events:?}",
        );

        let MarketWsMessage::Book(mut snapshot) = make_snapshot(
            market,
            asset_id_str,
            &[("0.45", "5"), ("0.49", "10"), ("0.51", "8"), ("0.55", "12")],
        ) else {
            unreachable!("make_snapshot must return a book message");
        };

        snapshot.timestamp = "1700000001998".to_string();
        snapshot.hash = snapshot_hash.map(str::to_string);

        for _ in 0..3 {
            assert!(recovery.begin_replacement());
            recovery.gate.open();
            handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
            assert!(matches!(
                &*recovery.outcome.borrow(),
                BookRecoveryOutcome::Rejected(PolymarketWsError::InvalidSnapshot(message))
                if message == "Book snapshot predates an update"
            ));
        }

        assert!(!recovery.is_accepted());
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));
        assert!(data_rx.try_recv().is_err());

        snapshot.timestamp = "1700000002000".to_string();
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);

        assert!(recovery.is_accepted());
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        let book = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("book entry");
        assert_eq!(
            book.bids_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![
                (
                    rust_decimal::Decimal::new(49, 2),
                    rust_decimal::Decimal::new(1000, 2)
                ),
                (
                    rust_decimal::Decimal::new(45, 2),
                    rust_decimal::Decimal::new(500, 2)
                ),
            ]
        );
    }

    #[rstest]
    fn matching_hash_recovers_lagging_snapshots(#[values(false, true)] effective: bool) {
        let (mut ctx, mut data_rx, instrument_id, mut snapshot) = integrity_context(effective);
        collect_delta_batches(&mut data_rx);
        ctx.book_snapshot_timeout = Duration::ZERO;
        handle_book_reconnect(&ctx, None);
        snapshot.timestamp = "1794388079083".to_string();
        hash_snapshot(&mut snapshot);

        let MarketWsMessage::PriceChange(mut pc) =
            integrity_change(&snapshot, "0.5", "23", snapshot.hash.as_deref().unwrap())
        else {
            unreachable!()
        };

        pc.timestamp = "1794388079085".to_string();
        let mut rejected = snapshot.clone();
        rejected.timestamp = pc.timestamp.clone();

        for message in [
            MarketWsMessage::PriceChange(pc.clone()),
            MarketWsMessage::Book(rejected),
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
            recovery.gate.open();
            handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
            assert!(recovery.is_accepted());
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

    const NEX_EPOCH: &str = "019b1a6e-4c2f-7a3d-8e51-3f9c0b7d2a64";
    const NEX_NEXT_EPOCH: &str = "019b1a6e-4c2f-7a3d-8e51-3f9c0b7d2a65";

    fn dispatch_nex(ctx: &WsMessageContext, message: &Value) {
        handle_market_message(MarketWsMessage::parse(&message.to_string()).unwrap(), ctx);
    }

    fn nex_change(asset_id: &str, price: &str, size: &str, side: &str, seq: u64) -> Value {
        serde_json::json!({
            "asset_id": asset_id,
            "price": price,
            "size": size,
            "side": side,
            "hash": "",
            "epoch": NEX_EPOCH,
            "seq": seq,
        })
    }

    #[rstest]
    #[case::stale("1700000000020", false, 44, "1700000000040", false)]
    #[case::equal("1700000000030", true, 43, "1700000000040", false)]
    #[case::fresh("1700000000035", true, 43, "1700000000040", false)]
    #[case::stale_after_cursor("1700000000035", true, 43, "1700000000020", true)]
    fn nex_change_older_than_unsequenced_snapshot_is_ignored(
        #[case] seq42_ts: &str,
        #[case] expect_seq42: bool,
        #[case] next_seq: u64,
        #[case] next_ts: &str,
        #[case] expect_recovery: bool,
        #[values(false, true)] effective: bool,
    ) {
        let (ctx, mut data_rx, instrument_id, snapshot) = integrity_context(effective);
        let asset = snapshot.asset_id.as_str();
        collect_delta_batches(&mut data_rx);

        let change = |seq: u64, price: &str, size: &str, timestamp: &str| {
            serde_json::json!({
                "event_type": "price_change",
                "market": snapshot.market,
                "timestamp": timestamp,
                "price_changes": [nex_change(asset, price, size, "BUY", seq)],
            })
        };

        dispatch_nex(&ctx, &change(41, "0.50", "19", "1700000000010"));
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);

        let mut newer = snapshot.clone();
        newer.bids = vec![level("0.5", "19")];
        newer.timestamp = "1700000000030".to_string();
        hash_snapshot(&mut newer);
        handle_market_message(MarketWsMessage::Book(newer), &ctx);
        collect_delta_batches(&mut data_rx);
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));

        dispatch_nex(&ctx, &change(42, "0.50", "21", seq42_ts));
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert_eq!(
            collect_delta_batches(&mut data_rx).len(),
            usize::from(expect_seq42),
        );
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .best_bid_size(),
            Some(Quantity::from(if expect_seq42 { "21.00" } else { "19.00" })),
        );

        dispatch_nex(&ctx, &change(next_seq, "0.50", "25", next_ts));
        assert_eq!(
            ctx.subscriptions.book_sync.book_gated(instrument_id),
            expect_recovery,
        );
        assert_eq!(
            collect_delta_batches(&mut data_rx).len(),
            usize::from(!expect_recovery),
        );
    }

    #[rstest]
    fn nex_change_covered_by_snapshot_does_not_establish_publisher(
        #[values(false, true)] effective: bool,
        #[values("0.50", "0.504")] stale_price: &str,
    ) {
        let (ctx, mut data_rx, instrument_id, snapshot) = integrity_context(effective);
        let asset = snapshot.asset_id.as_str();
        collect_delta_batches(&mut data_rx);

        let mut newer = snapshot.clone();
        newer.timestamp = "1700000000030".to_string();
        hash_snapshot(&mut newer);
        handle_market_message(MarketWsMessage::Book(newer), &ctx);
        collect_delta_batches(&mut data_rx);

        let change = |epoch: &str, seq: u64, price: &str, timestamp: &str| {
            let mut change = nex_change(asset, price, "21", "BUY", seq);
            change["epoch"] = epoch.into();
            serde_json::json!({
                "event_type": "price_change",
                "market": snapshot.market,
                "timestamp": timestamp,
                "price_changes": [change],
            })
        };

        dispatch_nex(&ctx, &change(NEX_EPOCH, 42, stale_price, "1700000000020"));
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(collect_delta_batches(&mut data_rx).is_empty());

        dispatch_nex(&ctx, &change(NEX_NEXT_EPOCH, 44, "0.50", "1700000000040"));
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
    }

    #[rstest]
    #[case::invalid_price("bad price", "21")]
    #[case::invalid_size("0.50", "bad size")]
    fn nex_change_covered_by_snapshot_preserves_malformed_level_recovery(
        #[case] price: &str,
        #[case] size: &str,
        #[values(false, true)] publisher_known: bool,
        #[values(false, true)] effective: bool,
    ) {
        let (ctx, mut data_rx, instrument_id, mut snapshot) = integrity_context(effective);
        let asset = snapshot.asset_id;
        let market = snapshot.market;

        let change = |seq, price, size, timestamp| {
            serde_json::json!({
                "event_type": "price_change",
                "market": market,
                "timestamp": timestamp,
                "price_changes": [nex_change(asset.as_str(), price, size, "BUY", seq)],
            })
        };

        if publisher_known {
            dispatch_nex(&ctx, &change(41, "0.50", "19", "1700000000010"));
        }

        snapshot.timestamp = "1700000000030".to_string();
        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        collect_delta_batches(&mut data_rx);

        dispatch_nex(&ctx, &change(42, price, size, "1700000000020"));

        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(collect_delta_batches(&mut data_rx).is_empty());
    }

    #[rstest]
    fn nex_change_covered_by_snapshot_preserves_sequence_gap(
        #[values(false, true)] effective: bool,
    ) {
        let (ctx, mut data_rx, instrument_id, snapshot) = integrity_context(effective);
        let asset = snapshot.asset_id.as_str();
        collect_delta_batches(&mut data_rx);

        let mut newer = snapshot.clone();
        newer.timestamp = "1700000000030".to_string();
        hash_snapshot(&mut newer);
        handle_market_message(MarketWsMessage::Book(newer), &ctx);
        collect_delta_batches(&mut data_rx);

        dispatch_nex(
            &ctx,
            &serde_json::json!({
                "event_type": "price_change",
                "market": snapshot.market,
                "timestamp": "1700000000020",
                "price_changes": [
                    nex_change(asset, "0.50", "21", "BUY", 42),
                    nex_change(asset, "0.50", "25", "BUY", 44),
                ],
            }),
        );

        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(collect_delta_batches(&mut data_rx).is_empty());
    }

    #[rstest]
    fn nex_sequence_filters_replays_per_asset(#[values(false, true)] effective: bool) {
        let (ctx, mut data_rx, yes, snapshot) = integrity_context(effective);
        let no_asset = "0xOTHER_OUTCOME";
        let no = seed_instrument(&ctx, no_asset, Price::from("0.01"), Quantity::from("0.01")).id();
        ctx.subscriptions.active_delta_subs.insert(no);
        handle_market_message(
            make_snapshot("0xMARKET", no_asset, &[("0.30", "37"), ("0.40", "11")]),
            &ctx,
        );
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 2);

        let yes_asset = snapshot.asset_id.as_str();
        let mut first = serde_json::json!({
            "event_type": "price_change",
            "market": snapshot.market,
            "timestamp": "1700000000010",
            "price_changes": [
                nex_change(yes_asset, "0.50", "19", "BUY", 42),
                nex_change(no_asset, "0.50", "19", "SELL", 42),
                nex_change(yes_asset, "0.40", "0", "BUY", 43),
                nex_change(no_asset, "0.40", "0", "SELL", 43),
            ],
        });

        for (entry, hash) in first["price_changes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .zip(["yes-final", "no-final", "yes-final", "no-final"])
        {
            entry["hash"] = serde_json::json!(hash);
        }

        dispatch_nex(&ctx, &first);
        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(
            batches
                .iter()
                .map(|batch| batch.instrument_id)
                .collect::<Vec<_>>(),
            [yes, no],
        );

        for batch in &batches {
            assert_eq!(batch.deltas.len(), 2);
            assert_eq!(batch.deltas[0].action, BookAction::Update);
            assert_eq!(batch.deltas[0].order.size, Quantity::from("19.00"));
            assert_eq!(batch.deltas[1].action, BookAction::Delete);
            assert_eq!(batch.deltas[1].flags, RecordFlag::F_LAST as u8);
        }

        let mut replay = first;
        replay["timestamp"] = serde_json::json!("1700000000011");
        replay["price_changes"][0]["size"] = serde_json::json!("101");
        dispatch_nex(&ctx, &replay);

        let mut stale = to_value(snapshot).unwrap();
        stale["event_type"] = serde_json::json!("book");
        stale["timestamp"] = serde_json::json!("1700000000012");
        stale["hash"] = serde_json::json!("");
        stale["epoch"] = serde_json::json!(NEX_EPOCH);
        stale["seq"] = serde_json::json!(42);
        dispatch_nex(&ctx, &stale);

        assert!(collect_delta_batches(&mut data_rx).is_empty());
        let yes_book = ctx.subscriptions.order_books.get(&yes).unwrap();
        let no_book = ctx.subscriptions.order_books.get(&no).unwrap();
        assert_eq!(
            yes_book.bids_as_map(None),
            IndexMap::from([(
                Price::from("0.50").as_decimal(),
                Quantity::from("19").as_decimal()
            )]),
        );
        assert_eq!(
            no_book.asks_as_map(None),
            IndexMap::from([(
                Price::from("0.50").as_decimal(),
                Quantity::from("19").as_decimal()
            )]),
        );
        assert_eq!(
            yes_book.asks_as_map(None),
            IndexMap::from([
                (
                    Price::from("0.70").as_decimal(),
                    Quantity::from("37").as_decimal()
                ),
                (
                    Price::from("0.80").as_decimal(),
                    Quantity::from("41").as_decimal()
                ),
            ]),
        );
        assert_eq!(
            no_book.bids_as_map(None),
            IndexMap::from([(
                Price::from("0.30").as_decimal(),
                Quantity::from("37").as_decimal()
            )]),
        );
        assert!(!ctx.subscriptions.book_sync.book_gated(yes));
        assert!(!ctx.subscriptions.book_sync.book_gated(no));
    }

    #[rstest]
    fn nex_sequence_seeds_from_snapshots_and_resets_on_reconnect(
        #[values(false, true)] effective: bool,
    ) {
        let (ctx, mut data_rx, instrument_id, snapshot) = integrity_context(effective);
        let asset = snapshot.asset_id.as_str();
        let mut image = to_value(snapshot.clone()).unwrap();
        image["event_type"] = serde_json::json!("book");
        image["epoch"] = serde_json::json!(NEX_EPOCH);
        image["seq"] = serde_json::json!(100);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);

        dispatch_nex(&ctx, &image);
        assert_eq!(
            collect_delta_batches(&mut data_rx).len(),
            usize::from(!effective)
        );

        image["epoch"] = serde_json::json!(NEX_NEXT_EPOCH);
        image["seq"] = serde_json::json!(50);
        dispatch_nex(&ctx, &image);
        assert_eq!(
            collect_delta_batches(&mut data_rx).len(),
            usize::from(!effective)
        );

        let mut change = nex_change(asset, "0.50", "9", "BUY", 51);
        change["epoch"] = serde_json::json!(NEX_NEXT_EPOCH);
        let mut update = serde_json::json!({
            "event_type": "price_change",
            "market": snapshot.market,
            "timestamp": "1700000000010",
            "price_changes": [change],
        });
        dispatch_nex(&ctx, &update);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);

        handle_book_reconnect(&ctx, None);
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(!ctx.subscriptions.order_books.contains_key(&instrument_id));

        image["timestamp"] = serde_json::json!("1700000000020");
        image["seq"] = serde_json::json!(7);
        image["hash"] = serde_json::json!("");
        dispatch_nex(&ctx, &image);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
        update["timestamp"] = serde_json::json!("1700000000030");
        update["price_changes"][0]["seq"] = serde_json::json!(8);
        dispatch_nex(&ctx, &update);

        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas[0].order.size, Quantity::from("9.00"));
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .best_bid_size(),
            Some(Quantity::from("9.00")),
        );
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
    }

    #[rstest]
    #[case::cached(false)]
    #[case::sequenced(true)]
    fn nex_initial_snapshot_respects_withheld_sequence(
        #[case] sequenced: bool,
        #[values(false, true)] effective: bool,
    ) {
        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = effective;
        let asset = "0xNEX_INITIAL";
        let instrument = seed_instrument(&ctx, asset, Price::from("0.01"), Quantity::from("1"));
        let instrument_id = instrument.id();
        assert!(
            ctx.subscriptions
                .add_delta_subscription_intent(instrument_id, effective)
        );

        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
            .unwrap();
        assert!(recovery.begin_replacement());

        let MarketWsMessage::Book(mut snapshot) =
            make_snapshot("0xMARKET", asset, &[("0.49", "10"), ("0.51", "8")])
        else {
            unreachable!()
        };

        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        dispatch_nex(
            &ctx,
            &serde_json::json!({
                "event_type": "price_change",
                "market": "0xMARKET",
                "timestamp": "1700000000010",
                "price_changes": [nex_change(asset, "0.49", "17", "BUY", 42)],
            }),
        );
        assert!(collect_delta_batches(&mut data_rx).is_empty());

        recovery.gate.open();

        if sequenced {
            snapshot.epoch = Some(NEX_EPOCH.parse().unwrap());
            snapshot.seq = Some(41);
            handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
            assert!(collect_delta_batches(&mut data_rx).is_empty());
            assert!(!recovery.is_accepted());

            snapshot.seq = Some(42);
            snapshot.timestamp = "1700000000010".to_string();
            snapshot.bids[0].size = "17".to_string();
        }

        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);

        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas[0].action, BookAction::Clear);
        assert_eq!(
            batches[0].deltas[1].order.size,
            Quantity::from(if sequenced { "17" } else { "10" }),
        );
        assert!(recovery.is_accepted());
    }

    #[rstest]
    fn nex_tick_reseed_rejects_stale_snapshots(
        #[values(false, true)] effective: bool,
        #[values(false, true)] clob_confirmed: bool,
    ) {
        let (ctx, mut data_rx, instrument_id, snapshot) = integrity_context(effective);
        let mut image = to_value(&snapshot).unwrap();
        image["event_type"] = serde_json::json!("book");
        image["hash"] = serde_json::json!("");
        image["epoch"] = serde_json::json!(NEX_EPOCH);
        image["seq"] = serde_json::json!(100);
        dispatch_nex(&ctx, &image);
        collect_delta_batches(&mut data_rx);

        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
            .unwrap();
        dispatch_nex(
            &ctx,
            &serde_json::json!({
                "event_type": "price_change",
                "market": snapshot.market,
                "timestamp": "1700000000015",
                "price_changes": [nex_change(snapshot.asset_id.as_str(), "0.50", "17", "BUY", 109)],
            }),
        );

        if clob_confirmed {
            ctx.subscriptions.reset_tick_book(
                instrument_id,
                snapshot.asset_id.as_str(),
                BookIntegrity::expect_confirmed_tick(
                    rust_decimal::Decimal::new(1, 2),
                    parse_timestamp_ms("1700000000017").unwrap(),
                ),
                ctx.book_snapshot_timeout,
                &ctx.tasks,
                ctx.subscriptions.book_integrity.lock(),
            );
        }

        handle_market_message(
            make_tick_change_at(
                snapshot.market.as_str(),
                snapshot.asset_id.as_str(),
                "0.01",
                "0.001",
                if clob_confirmed {
                    "1700000000018"
                } else {
                    "1700000000010"
                },
            ),
            &ctx,
        );

        assert!(recovery.begin_replacement());
        recovery.gate.open();
        image["timestamp"] = serde_json::json!("1700000000020");
        image["tick_size"] = serde_json::json!("0.001");
        image["bids"][1]["price"] = serde_json::json!("0.501");
        image["seq"] = serde_json::json!(108);
        dispatch_nex(&ctx, &image);

        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(matches!(
            &*recovery.outcome.borrow(),
            BookRecoveryOutcome::Rejected(PolymarketWsError::InvalidSnapshot(message))
                if message == "Book snapshot predates an update"
        ));

        image["seq"] = serde_json::json!(109);
        if clob_confirmed {
            image["timestamp"] = serde_json::json!("1700000000016");
            dispatch_nex(&ctx, &image);
            assert!(collect_delta_batches(&mut data_rx).is_empty());
            assert!(!recovery.is_accepted());
            image["timestamp"] = serde_json::json!("1700000000020");
        }

        dispatch_nex(&ctx, &image);
        let batches = collect_delta_batches(&mut data_rx);

        assert_eq!(batches.len(), 1);
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&instrument_id)
                .unwrap()
                .best_bid_price(),
            Some(Price::from("0.501")),
        );
        assert!(recovery.is_accepted());
    }

    #[rstest]
    #[case::sequenced(false)]
    #[case::cached_tick_reseed(true)]
    #[tokio::test]
    async fn nex_epoch_reset_recovers_after_a_regressed_timestamp(
        #[case] cached_tick_reseed: bool,
        #[values(false, true)] effective: bool,
    ) {
        let (ctx, mut data_rx, id, mut snapshot) = integrity_context(effective);
        snapshot.epoch = Some(NEX_EPOCH.parse().unwrap());
        snapshot.seq = Some(42);
        snapshot.timestamp = "1700000000100".to_string();
        snapshot.hash = None;
        let mut retired_snapshot = snapshot.clone();
        retired_snapshot.timestamp = "retired timestamp".to_string();
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        collect_delta_batches(&mut data_rx);

        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, id)
            .unwrap();
        let mut change = nex_change(snapshot.asset_id.as_str(), "0.50", "31", "BUY", 3);
        change["epoch"] = serde_json::json!(NEX_NEXT_EPOCH);
        let mut update = serde_json::json!({
            "event_type": "price_change",
            "market": snapshot.market,
            "timestamp": "1700000000099",
            "price_changes": [change],
        });
        dispatch_nex(&ctx, &update);
        assert!(recovery.begin_replacement());
        recovery.gate.open();

        let mut cached = snapshot.clone();
        cached.epoch = None;
        cached.seq = None;
        cached.bids[1].size = "29".to_string();
        hash_snapshot(&mut cached);
        let mut old_change = nex_change(snapshot.asset_id.as_str(), "0.50", "29", "BUY", 43);
        old_change["hash"] = serde_json::json!(cached.hash);
        let mut old_update = serde_json::json!({
            "event_type": "price_change",
            "market": snapshot.market,
            "timestamp": "1700000000101",
            "price_changes": [old_change],
        });
        dispatch_nex(&ctx, &old_update);
        handle_market_message(MarketWsMessage::Book(cached), &ctx);
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(!recovery.is_accepted());

        snapshot.epoch = Some(NEX_NEXT_EPOCH.parse().unwrap());
        snapshot.seq = Some(2);
        snapshot.timestamp = "1700000000101".to_string();
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(!recovery.is_accepted());

        snapshot.seq = Some(3);
        snapshot.bids[1].size = "31".to_string();
        snapshot.timestamp = "1700000000100".to_string();
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
        assert!(recovery.is_accepted());

        if cached_tick_reseed {
            snapshot.epoch = None;
            snapshot.seq = None;
            snapshot.timestamp = "1700000000101".to_string();
            handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
            collect_delta_batches(&mut data_rx);

            let reseed = ctx
                .subscriptions
                .book_sync
                .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, id)
                .unwrap();
            handle_market_message(
                make_tick_change_at(
                    snapshot.market.as_str(),
                    snapshot.asset_id.as_str(),
                    "0.01",
                    "0.001",
                    "1700000000102",
                ),
                &ctx,
            );
            assert!(reseed.begin_replacement());
            reseed.gate.open();

            snapshot.tick_size = Some("0.001".to_string());
            snapshot.timestamp = "1700000000103".to_string();
            handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
            assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
            assert!(reseed.is_accepted());
        }

        old_update["timestamp"] = serde_json::json!("1700000000104");
        dispatch_nex(&ctx, &old_update);
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(!ctx.subscriptions.book_sync.book_gated(id));

        handle_market_message(MarketWsMessage::Book(retired_snapshot), &ctx);
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(!ctx.subscriptions.book_sync.book_gated(id));

        if cached_tick_reseed {
            let asset = old_update["price_changes"][0]["asset_id"].as_str().unwrap();
            let mut unsequenced = nex_change(asset, "0.50", "34", "BUY", 43);
            let fields = unsequenced.as_object_mut().unwrap();
            fields.remove("epoch");
            fields.remove("seq");
            old_update["price_changes"]
                .as_array_mut()
                .unwrap()
                .push(unsequenced);
            dispatch_nex(&ctx, &old_update);
            let batches = collect_delta_batches(&mut data_rx);
            assert_eq!(batches.len(), 1);
            assert_eq!(batches[0].deltas[0].order.size, Quantity::from("34.00"));
            assert!(!ctx.subscriptions.book_sync.book_gated(id));
        }

        update["timestamp"] = serde_json::json!("1700000000105");
        update["price_changes"][0]["seq"] = serde_json::json!(4);
        update["price_changes"][0]["size"] = serde_json::json!("32");
        dispatch_nex(&ctx, &update);
        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas[0].order.size, Quantity::from("32.00"));
    }

    #[rstest]
    #[case::retired_tail(false)]
    #[case::retired_partial_prefix(true)]
    fn nex_recovery_ignores_retired_epoch_in_batch(
        #[case] retired_partial_prefix: bool,
        #[values(false, true)] effective: bool,
    ) {
        let (ctx, mut data_rx, id, mut snapshot) = integrity_context(effective);
        snapshot.epoch = Some(NEX_EPOCH.parse().unwrap());
        snapshot.seq = Some(42);
        snapshot.timestamp = "1700000000100".to_string();
        snapshot.hash = None;
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        collect_delta_batches(&mut data_rx);

        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, id)
            .unwrap();
        let asset = snapshot.asset_id.as_str();
        let mut change = nex_change(asset, "0.50", "31", "BUY", 3);
        change["epoch"] = serde_json::json!(NEX_NEXT_EPOCH);
        let mut update = serde_json::json!({
            "event_type": "price_change",
            "market": snapshot.market,
            "timestamp": "1700000000101",
            "price_changes": [change],
        });

        if !retired_partial_prefix {
            dispatch_nex(&ctx, &update);
        }

        update["timestamp"] = serde_json::json!("1700000000102");
        update["price_changes"][0]["seq"] = serde_json::json!(4);
        update["price_changes"][0]["size"] = serde_json::json!("32");
        let mut retired = nex_change(asset, "0.50", "99", "BUY", 43);
        let changes = update["price_changes"].as_array_mut().unwrap();

        if retired_partial_prefix {
            retired.as_object_mut().unwrap().remove("seq");
            changes.insert(0, retired);
        } else {
            changes.push(retired);
        }

        dispatch_nex(&ctx, &update);
        assert!(collect_delta_batches(&mut data_rx).is_empty());

        assert!(recovery.begin_replacement());
        recovery.gate.open();
        snapshot.epoch = Some(NEX_NEXT_EPOCH.parse().unwrap());
        snapshot.seq = Some(3);
        snapshot.bids[1].size = "31".to_string();
        snapshot.timestamp = "1700000000103".to_string();
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(!recovery.is_accepted());

        snapshot.seq = Some(4);
        snapshot.bids[1].size = "32".to_string();
        snapshot.timestamp = "1700000000102".to_string();
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
        assert!(recovery.is_accepted());
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&id)
                .unwrap()
                .best_bid_size(),
            Some(Quantity::from("32.00")),
        );
    }

    #[rstest]
    #[case::publisher_change("1700000000102", false, false)]
    #[case::publisher_change_with_regressed_timestamp("1700000000100", false, false)]
    #[case::unsequenced_prefix("1700000000102", true, false)]
    #[case::incomplete_publisher_change("1700000000100", false, true)]
    #[tokio::test]
    async fn nex_cached_snapshot_gates_invalid_first_batch(
        #[case] timestamp: &str,
        #[case] unsequenced_prefix: bool,
        #[case] missing_sequence: bool,
        #[values(false, true)] effective: bool,
    ) {
        let (mut ctx, mut data_rx, id, mut snapshot) = integrity_context(effective);
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let asset = snapshot.asset_id.as_str();
        ctx.subscriptions.ws_client =
            crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(ws_tx, &[asset]);

        snapshot.epoch = Some(NEX_EPOCH.parse().unwrap());
        snapshot.seq = Some(42);
        snapshot.timestamp = "1700000000100".to_string();
        snapshot.hash = None;
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        snapshot.epoch = None;
        snapshot.seq = None;
        snapshot.timestamp = "1700000000101".to_string();
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        collect_delta_batches(&mut data_rx);

        let mut change = nex_change(asset, "0.50", "31", "BUY", 43);
        let mut changes = Vec::new();

        if unsequenced_prefix {
            let mut partial = nex_change(asset, "0.50", "99", "BUY", 42);
            let fields = partial.as_object_mut().unwrap();
            fields.remove("epoch");
            fields.remove("seq");
            changes.push(partial);
        } else {
            change["epoch"] = serde_json::json!(NEX_NEXT_EPOCH);
            change["seq"] = serde_json::json!(3);
        }

        let epoch = change["epoch"].as_str().unwrap().parse().unwrap();
        let seq = change["seq"].as_u64().unwrap();
        if missing_sequence {
            change.as_object_mut().unwrap().remove("seq");
        }

        changes.push(change);
        dispatch_nex(
            &ctx,
            &serde_json::json!({
                "event_type": "price_change",
                "market": snapshot.market,
                "timestamp": timestamp,
                "price_changes": changes,
            }),
        );

        let delayed = nex_change(asset, "0.50", "98", "BUY", 43);
        dispatch_nex(
            &ctx,
            &serde_json::json!({
                "event_type": "price_change",
                "market": snapshot.market,
                "timestamp": "1700000000101",
                "price_changes": [delayed],
            }),
        );
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(ctx.subscriptions.book_sync.book_gated(id));

        let HandlerCommand::CycleMarketSubscription {
            asset_ids,
            gate,
            responder,
            ..
        } = tokio::time::timeout(StdDuration::from_secs(5), ws_rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected a subscription replacement");
        };

        assert_eq!(asset_ids, [asset.to_string()]);
        gate.open();
        snapshot.epoch = Some(epoch);
        snapshot.seq = Some(seq);
        snapshot.bids[1].size = "31".to_string();
        snapshot.timestamp = "1700000000103".to_string();
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
        assert!(!ctx.subscriptions.book_sync.book_gated(id));
        responder.send(CycleMarketOutcome::Completed).unwrap();
    }

    #[rstest]
    #[case::sequenced(false, false, true)]
    #[case::missing_sequence(true, false, true)]
    #[case::snapshot_first(false, false, false)]
    #[case::unknown_publisher(true, true, true)]
    fn nex_rollover_retires_previous_publisher_recovery_evidence(
        #[case] missing_sequence: bool,
        #[case] unknown_publisher: bool,
        #[case] incremental_first: bool,
        #[values(false, true)] effective: bool,
    ) {
        let (ctx, mut data_rx, id, mut snapshot) = integrity_context(effective);
        snapshot.epoch = Some(NEX_EPOCH.parse().unwrap());
        snapshot.seq = Some(42);
        snapshot.timestamp = "1700000000100".to_string();
        snapshot.hash = None;
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        collect_delta_batches(&mut data_rx);

        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, id)
            .unwrap();
        let asset = snapshot.asset_id.as_str();
        let mut old_change = nex_change(asset, "0.50", "29", "BUY", 44);
        if missing_sequence {
            old_change.as_object_mut().unwrap().remove("seq");
        }

        if unknown_publisher {
            old_change.as_object_mut().unwrap().remove("epoch");
        }

        let update = |timestamp: &str, change: Value| {
            serde_json::json!({
                "event_type": "price_change",
                "market": snapshot.market,
                "timestamp": timestamp,
                "price_changes": [change],
            })
        };

        if unknown_publisher {
            let positioned = nex_change(asset, "0.50", "29", "BUY", 44);
            dispatch_nex(&ctx, &update("1700000000200", positioned));
        }

        let old_timestamp = if unknown_publisher {
            "1700000000110"
        } else {
            "1700000000200"
        };

        dispatch_nex(&ctx, &update(old_timestamp, old_change));
        let mut change = nex_change(asset, "0.50", "31", "BUY", 3);
        change["epoch"] = serde_json::json!(NEX_NEXT_EPOCH);
        if incremental_first {
            dispatch_nex(&ctx, &update("1700000000110", change.clone()));
        }

        assert!(recovery.begin_replacement());
        recovery.gate.open();
        let mut replacement = snapshot.clone();
        replacement.epoch = Some(NEX_NEXT_EPOCH.parse().unwrap());
        replacement.seq = Some(3);
        replacement.bids[1].size = "31".to_string();
        replacement.timestamp = "1700000000110".to_string();
        if unknown_publisher {
            handle_market_message(MarketWsMessage::Book(replacement.clone()), &ctx);
            assert!(collect_delta_batches(&mut data_rx).is_empty());
            assert!(!recovery.is_accepted());
            replacement.timestamp = "1700000000111".to_string();
        }

        handle_market_message(MarketWsMessage::Book(replacement), &ctx);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
        assert!(recovery.is_accepted());

        change["seq"] = serde_json::json!(4);
        change["size"] = serde_json::json!("32");

        dispatch_nex(&ctx, &update("1700000000120", change));
        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas[0].order.size, Quantity::from("32.00"));
        assert!(!ctx.subscriptions.book_sync.book_gated(id));
    }

    #[rstest]
    #[case::covered_sequence(true)]
    #[case::verified_hash(false)]
    fn nex_replacement_consumes_hash_evidence(
        #[case] covering_position: bool,
        #[values(false, true)] effective: bool,
    ) {
        let (ctx, mut data_rx, id, mut snapshot) = integrity_context(effective);
        snapshot.epoch = Some(NEX_EPOCH.parse().unwrap());
        snapshot.seq = Some(42);
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        collect_delta_batches(&mut data_rx);

        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, id)
            .unwrap();
        snapshot.timestamp = "1700000000010".to_string();
        snapshot.epoch = None;
        snapshot.seq = None;
        snapshot.bids[1].size = "31".to_string();
        hash_snapshot(&mut snapshot);
        let mut change = nex_change(snapshot.asset_id.as_str(), "0.50", "31", "BUY", 44);
        change["hash"] = serde_json::json!(snapshot.hash);
        dispatch_nex(
            &ctx,
            &serde_json::json!({
                "event_type": "price_change",
                "market": snapshot.market,
                "timestamp": "1700000000020",
                "price_changes": [change],
            }),
        );
        assert!(recovery.begin_replacement());
        recovery.gate.open();

        let mut unverifiable = snapshot.clone();
        unverifiable.last_trade_price = None;
        handle_market_message(MarketWsMessage::Book(unverifiable), &ctx);
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(!recovery.is_accepted());
        assert!(ctx.subscriptions.order_books.contains_key(&id));

        let mut corrupt = snapshot.clone();
        corrupt.bids[1].size = "99".to_string();
        handle_market_message(MarketWsMessage::Book(corrupt), &ctx);
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(!recovery.is_accepted());
        assert!(!ctx.subscriptions.order_books.contains_key(&id));

        let mut replacement = snapshot.clone();
        if covering_position {
            replacement.epoch = Some(NEX_EPOCH.parse().unwrap());
            replacement.seq = Some(44);
            replacement.hash = None;
            replacement.bids[1].size = "32".to_string();
        }

        handle_market_message(MarketWsMessage::Book(replacement), &ctx);
        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas[0].action, BookAction::Clear);
        assert!(recovery.is_accepted());
        assert!(
            !ctx.subscriptions.book_integrity.lock()[&id]
                .matches_withheld_hash(snapshot.hash.as_deref())
        );

        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&id)
                .unwrap()
                .best_bid_size(),
            Some(Quantity::from(if covering_position {
                "32.00"
            } else {
                "31.00"
            })),
        );
    }

    #[rstest]
    #[tokio::test]
    async fn nex_cached_replacement_gates_stale_first_sequenced_update(
        #[values(false, true)] effective: bool,
    ) {
        let (mut ctx, mut data_rx, id, mut snapshot) = integrity_context(effective);
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let asset = snapshot.asset_id.as_str();
        ctx.subscriptions.ws_client =
            crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(ws_tx, &[asset]);

        snapshot.epoch = Some(NEX_EPOCH.parse().unwrap());
        snapshot.seq = Some(42);
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        collect_delta_batches(&mut data_rx);

        let recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, id)
            .unwrap();
        snapshot.timestamp = "1700000000010".to_string();
        snapshot.epoch = None;
        snapshot.seq = None;
        snapshot.bids[1].size = "31".to_string();
        hash_snapshot(&mut snapshot);
        let mut withheld = nex_change(asset, "0.50", "31", "BUY", 44);
        withheld["hash"] = serde_json::json!(snapshot.hash);

        let update = |timestamp: &str, change: Value| {
            serde_json::json!({
                "event_type": "price_change",
                "market": snapshot.market,
                "timestamp": timestamp,
                "price_changes": [change],
            })
        };

        dispatch_nex(&ctx, &update("1700000000020", withheld));
        assert!(recovery.begin_replacement());
        recovery.gate.open();
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
        assert!(recovery.is_accepted());

        dispatch_nex(
            &ctx,
            &update("1700000000015", nex_change(asset, "0.4", "33", "BUY", 45)),
        );
        dispatch_nex(
            &ctx,
            &update("1700000000021", nex_change(asset, "0.5", "34", "BUY", 46)),
        );
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(ctx.subscriptions.book_sync.book_gated(id));

        let HandlerCommand::CycleMarketSubscription {
            asset_ids,
            gate,
            responder,
            ..
        } = tokio::time::timeout(StdDuration::from_secs(5), ws_rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected a subscription replacement");
        };

        assert_eq!(asset_ids, [asset.to_string()]);
        gate.open();
        snapshot.epoch = Some(NEX_EPOCH.parse().unwrap());
        snapshot.seq = Some(46);
        snapshot.hash = None;
        snapshot.timestamp = "1700000000021".to_string();
        snapshot.bids[0].size = "33".to_string();
        snapshot.bids[1].size = "34".to_string();
        handle_market_message(MarketWsMessage::Book(snapshot), &ctx);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
        assert!(!ctx.subscriptions.book_sync.book_gated(id));
        responder.send(CycleMarketOutcome::Completed).unwrap();
    }

    #[rstest]
    #[case::gap("gap")]
    #[case::publisher_reset("publisher_reset")]
    #[case::unsequenced("unsequenced")]
    #[case::malformed_level("malformed_level")]
    #[case::off_grid("off_grid")]
    #[case::crossed("crossed")]
    #[tokio::test]
    async fn nex_sequence_loss_uses_one_replacement(
        #[case] failure: &str,
        #[values(false, true)] effective: bool,
    ) {
        let (mut ctx, mut data_rx, instrument_id, snapshot) = integrity_context(effective);
        let asset = snapshot.asset_id.as_str();
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.subscriptions.ws_client =
            crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(ws_tx, &[asset]);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);

        let update = |timestamp: &str, changes: &[Value]| {
            serde_json::json!({
                "event_type": "price_change",
                "market": snapshot.market,
                "timestamp": timestamp,
                "price_changes": changes,
            })
        };

        dispatch_nex(
            &ctx,
            &update(
                "1700000000010",
                &[nex_change(asset, "0.50", "20", "BUY", 42)],
            ),
        );
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);

        let mut invalid = nex_change(asset, "0.50", "100", "BUY", 44);
        match failure {
            "gap" => invalid["seq"] = serde_json::json!(45),
            "publisher_reset" => invalid["epoch"] = serde_json::json!(NEX_NEXT_EPOCH),
            "unsequenced" => {
                invalid.as_object_mut().unwrap().remove("epoch");
                invalid.as_object_mut().unwrap().remove("seq");
            }
            "malformed_level" => invalid["price"] = serde_json::json!("bad price"),
            "off_grid" => invalid["price"] = serde_json::json!("0.504"),
            "crossed" => invalid["price"] = serde_json::json!("0.75"),
            _ => unreachable!(),
        }

        let mut replayed = nex_change(asset, "0.50", "20", "BUY", 42);
        replayed["hash"] = serde_json::json!("prior-book");
        let broken = update(
            "1700000000030",
            &[
                nex_change(asset, "0.50", "99", "BUY", 43),
                invalid,
                replayed,
            ],
        );
        dispatch_nex(&ctx, &broken);
        dispatch_nex(&ctx, &broken);
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(
            ctx.subscriptions.book_integrity.lock()[&instrument_id].is_stale_snapshot(
                UnixNanos::from(1_700_000_000_020_000_000_u64),
                None,
                || false
            )
        );
        assert!(
            !ctx.subscriptions.book_integrity.lock()[&instrument_id]
                .matches_withheld_hash(Some("prior-book"))
        );

        let withheld_epoch = if failure == "publisher_reset" {
            NEX_NEXT_EPOCH
        } else {
            NEX_EPOCH
        };

        let withheld_change = |size, seq| {
            let mut change = nex_change(asset, "0.50", size, "BUY", seq);
            change["epoch"] = serde_json::json!(withheld_epoch);
            change
        };

        dispatch_nex(
            &ctx,
            &update("1700000000035", &[withheld_change("200", 99)]),
        );
        assert!(collect_delta_batches(&mut data_rx).is_empty());

        {
            let integrity = ctx.subscriptions.book_integrity.lock();
            let state = &integrity[&instrument_id];
            assert!(state.is_stale_snapshot(
                UnixNanos::from(1_700_000_000_035_000_000_u64),
                None,
                || false
            ));
            assert!(state.is_stale_position(Some((withheld_epoch.parse().unwrap(), 98))));
        }

        let epoch = withheld_epoch.parse().unwrap();
        dispatch_nex(
            &ctx,
            &update("1700000000034", &[withheld_change("200", 100)]),
        );
        assert!(
            ctx.subscriptions.book_integrity.lock()[&instrument_id]
                .is_stale_position(Some((epoch, 99)))
        );

        let mut incomplete = withheld_change("300", 102);
        incomplete.as_object_mut().unwrap().remove("seq");
        dispatch_nex(
            &ctx,
            &update("1700000000033", &[withheld_change("220", 101), incomplete]),
        );

        {
            let integrity = ctx.subscriptions.book_integrity.lock();
            let state = &integrity[&instrument_id];
            assert!(state.is_stale_position(Some((epoch, 100))));
            assert!(state.is_stale_snapshot(
                UnixNanos::from(1_700_000_000_035_000_000_u64),
                Some((epoch, 101)),
                || false
            ));
        }

        assert!(collect_delta_batches(&mut data_rx).is_empty());

        let HandlerCommand::CycleMarketSubscription {
            asset_ids,
            responder,
            gate,
            ..
        } = tokio::time::timeout(StdDuration::from_secs(5), ws_rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("Expected the owned replacement subscription");
        };

        assert_eq!(asset_ids, [asset.to_string()]);
        assert!(ws_rx.try_recv().is_err());

        let mut replay = to_value(snapshot.clone()).unwrap();
        replay["event_type"] = serde_json::json!("book");
        replay["timestamp"] = serde_json::json!("1700000000036");
        replay["hash"] = serde_json::json!("");
        dispatch_nex(&ctx, &replay);
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        gate.open();

        let mut covering = replay.clone();
        covering["epoch"] = serde_json::json!(withheld_epoch);
        covering["seq"] = serde_json::json!(101);
        covering["timestamp"] = serde_json::json!("1700000000035");
        dispatch_nex(&ctx, &covering);
        assert!(collect_delta_batches(&mut data_rx).is_empty());
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));

        dispatch_nex(&ctx, &replay);
        assert_eq!(collect_delta_batches(&mut data_rx).len(), 1);
        responder.send(CycleMarketOutcome::Completed).unwrap();

        dispatch_nex(
            &ctx,
            &update("1700000000040", &[withheld_change("17", 200)]),
        );
        let batches = collect_delta_batches(&mut data_rx);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].deltas[0].order.size, Quantity::from("17.00"));
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(ws_rx.try_recv().is_err());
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
    #[case::gamma_then_websocket(false)]
    #[case::websocket_then_gamma(true)]
    fn live_tick_wins_both_gamma_websocket_arrival_orders(#[case] websocket_first: bool) {
        let asset_id = "0xTOKEN_ORDERING";
        let market = "0xMARKET";
        let (ctx, mut data_rx) = make_ws_ctx();
        let gamma_instrument =
            seed_instrument(&ctx, asset_id, Price::from("0.01"), Quantity::from("0.01"));

        let apply_gamma = || {
            apply_live_instrument(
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
            )
        };

        if websocket_first {
            handle_market_message(make_tick_change(market, asset_id, "0.01", "0.005"), &ctx);
            assert!(apply_gamma());
        } else {
            assert!(apply_gamma());
            handle_market_message(make_tick_change(market, asset_id, "0.01", "0.005"), &ctx);
        }

        let effective = ctx
            .instruments
            .get_cloned(&gamma_instrument.id())
            .expect("effective instrument");

        let published = std::iter::from_fn(|| data_rx.try_recv().ok())
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::Instrument(instrument)) => Some(instrument),
                _ => None,
            })
            .last()
            .expect("published instrument");

        for instrument in [&effective, &published] {
            assert_eq!(instrument.price_precision(), 4);
            assert_eq!(instrument.price_increment(), Price::from("0.005"));
            assert_eq!(instrument.price_increment().precision, 4);
        }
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
            .is_connected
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

    fn integrity_context(
        effective: bool,
    ) -> (
        TestWsContext,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        InstrumentId,
        PolymarketBookSnapshot,
    ) {
        let (mut ctx, rx) = make_ws_ctx();
        ctx.compute_effective_deltas = effective;
        let instrument = seed_instrument(
            &ctx,
            "0xINTEGRITY",
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let instrument_id = instrument.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        let mut snapshot = PolymarketBookSnapshot {
            market: Ustr::from("0xMARKET"),
            asset_id: Ustr::from("0xINTEGRITY"),
            bids: vec![level("0.4", "11"), level("0.5", "23")],
            asks: vec![level("0.8", "41"), level("0.7", "37")],
            timestamp: "1700000000000".to_string(),
            hash: None,
            epoch: None,
            seq: None,
            min_order_size: Some("5".to_string()),
            tick_size: Some("0.01".to_string()),
            neg_risk: Some(false),
            last_trade_price: Some("0.080".to_string()),
            version: None,
        };

        hash_snapshot(&mut snapshot);
        handle_market_message(MarketWsMessage::Book(snapshot.clone()), &ctx);
        (ctx, rx, instrument_id, snapshot)
    }

    fn hash_snapshot(snapshot: &mut PolymarketBookSnapshot) {
        snapshot.hash = crate::websocket::parse::book_snapshot_hash(snapshot, None, None).unwrap();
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
    #[case::wire_ordinary(false, false)]
    #[case::effective_ordinary(true, false)]
    #[case::wire_crossing(false, true)]
    #[case::effective_crossing(true, true)]
    #[ignore = "Criterion price-change book application benchmark"]
    fn price_change_book_application_benchmark(
        #[case] compute_effective_deltas: bool,
        #[case] crossing: bool,
    ) {
        let messages: Vec<MarketWsMessage> = serde_json::from_str(include_str!(
            "../../test_data/ws_market_price_change_crossing_burst.json"
        ))
        .unwrap();

        let MarketWsMessage::Book(snapshot) = &messages[0] else {
            panic!("capture must start with a book");
        };

        let (mut ctx, _data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = compute_effective_deltas;
        let instrument = seed_instrument(
            &ctx,
            snapshot.asset_id.as_str(),
            Price::from("0.001"),
            Quantity::from("0.01"),
        );
        let instrument_id = instrument.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        let update_index = if crossing { messages.len() - 4 } else { 1 };
        for message in &messages[..update_index] {
            handle_market_message(message.clone(), &ctx);
        }

        let MarketWsMessage::PriceChange(quotes) = &messages[update_index] else {
            panic!("capture must contain a price change");
        };

        let changes: Vec<_> = quotes
            .price_changes
            .iter()
            .filter(|change| change.asset_id == snapshot.asset_id)
            .collect();
        let meta = *ctx
            .subscriptions
            .token_meta
            .get(&snapshot.asset_id)
            .unwrap();
        let state = BookIntegrity::default();
        let ts_event = parse_timestamp_ms(&quotes.timestamp).unwrap();
        let ts_init = ts_event;
        let seed = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .unwrap()
            .clone();

        let parse = || {
            let ts_event = parse_timestamp_ms(black_box(&quotes.timestamp)).unwrap();
            let deltas = parse_book_deltas(
                black_box(&changes),
                meta.instrument_id,
                meta.price_precision,
                meta.size_precision,
                ts_event,
                ts_init,
            )
            .into_iter()
            .collect::<anyhow::Result<Vec<_>>>()
            .unwrap();
            OrderBookDeltas::new(meta.instrument_id, deltas)
        };

        let apply = || {
            let ts_event = parse_timestamp_ms(black_box(&quotes.timestamp)).unwrap();
            apply_book_changes(
                &ctx,
                meta,
                black_box(&changes),
                ts_event,
                ts_init,
                &state,
                false,
            )
            .unwrap()
            .unwrap()
        };

        let parsed = parse();
        let applied = apply();
        let mut expected = parsed.clone();
        if crossing {
            expected.deltas[0].flags = 0;

            for (price, flags) in [("0.311", 0), ("0.301", RecordFlag::F_LAST as u8)] {
                let order = BookOrder::new(
                    OrderSide::Buy,
                    Price::from(price),
                    Quantity::zero(meta.size_precision),
                    0,
                );

                expected.deltas.push(OrderBookDelta::new(
                    instrument_id,
                    BookAction::Delete,
                    order,
                    flags,
                    0,
                    ts_event,
                    ts_init,
                ));
            }
        }

        let book = ctx.subscriptions.order_books.get(&instrument_id).unwrap();

        let (best_bid, best_ask) = if crossing {
            ("0.290", "0.301")
        } else {
            ("0.301", "0.397")
        };

        assert_eq!(changes.len(), 1);
        assert_eq!(parsed.deltas.len(), 1);
        assert_eq!(applied.instrument_id, expected.instrument_id);
        assert_eq!(applied.flags, expected.flags);
        assert_eq!(applied.sequence, expected.sequence);
        assert_eq!(applied.ts_event, expected.ts_event);
        assert_eq!(applied.ts_init, expected.ts_init);
        assert_eq!(applied.deltas.len(), expected.deltas.len());

        for (actual, expected) in applied.deltas.iter().zip(&expected.deltas) {
            assert_eq!(actual.instrument_id, expected.instrument_id);
            assert_eq!(actual.action, expected.action);
            assert_eq!(actual.order.side, expected.order.side);
            assert_eq!(actual.order.price, expected.order.price);
            assert_eq!(actual.order.size, expected.order.size);
            assert_eq!(actual.order.order_id, expected.order.order_id);
            assert_eq!(actual.flags, expected.flags);
            assert_eq!(actual.sequence, expected.sequence);
            assert_eq!(actual.ts_event, expected.ts_event);
            assert_eq!(actual.ts_init, expected.ts_init);
        }

        assert_eq!(book.best_bid_price(), Some(Price::from(best_bid)));
        assert_eq!(book.best_ask_price(), Some(Price::from(best_ask)));
        drop(book);

        let mode = if compute_effective_deltas {
            "effective"
        } else {
            "wire"
        };

        let workload = if crossing { "crossing" } else { "ordinary" };

        let reset = || {
            ctx.subscriptions
                .order_books
                .insert(instrument_id, seed.clone());
        };

        let mut criterion = Criterion::default()
            .warm_up_time(StdDuration::from_secs(1))
            .measurement_time(StdDuration::from_secs(3));
        let mut group =
            criterion.benchmark_group(format!("dispatch/book_application/{mode}/{workload}"));
        group.throughput(Throughput::Elements(1));
        group.bench_function("parse_only", |b| {
            b.iter_batched(reset, |()| black_box(parse()), BatchSize::PerIteration);
        });

        group.bench_function("with_book", |b| {
            b.iter_batched(reset, |()| black_box(apply()), BatchSize::PerIteration);
        });

        group.finish();
        criterion.final_summary();
    }

    #[rstest]
    fn price_change_emits_delta_and_updates_local_book_when_disabled() {
        let asset_id_str = "0xTOKEN10";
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

        // Incremental deltas require an accepted snapshot; seed one so this
        // test exercises the steady-state path with effective deltas disabled.
        handle_market_message(
            make_snapshot(
                market,
                asset_id_str,
                &[("0.50", "10"), ("0.54", "5"), ("0.56", "8"), ("0.59", "12")],
            ),
            &ctx,
        );

        while data_rx.try_recv().is_ok() {}

        let pc = make_price_change(market, asset_id_str, "0.50", "20");
        handle_market_message(pc, &ctx);

        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, DataEvent::Data(NautilusData::BookDeltas(_)))),
            "delta must be emitted on the not-pending happy path: {events:?}",
        );

        let book = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("book entry");
        assert_eq!(
            book.bids_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![
                (
                    rust_decimal::Decimal::new(54, 2),
                    rust_decimal::Decimal::new(500, 2)
                ),
                (
                    rust_decimal::Decimal::new(50, 2),
                    rust_decimal::Decimal::new(2000, 2)
                ),
            ]
        );
        assert_eq!(
            book.asks_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![
                (
                    rust_decimal::Decimal::new(56, 2),
                    rust_decimal::Decimal::new(800, 2)
                ),
                (
                    rust_decimal::Decimal::new(59, 2),
                    rust_decimal::Decimal::new(1200, 2)
                ),
            ]
        );
    }

    #[rstest]
    fn price_change_batches_interleaved_changes_by_instrument() {
        let asset_a = "0xTOKEN-A";
        let asset_b = "0xTOKEN-B";
        let asset_unknown = "0xTOKEN-UNKNOWN";
        let market = Ustr::from("0xMARKET");
        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = true;
        let instrument_a =
            seed_instrument(&ctx, asset_a, Price::from("0.001"), Quantity::from("0.01")).id();
        let instrument_b =
            seed_instrument(&ctx, asset_b, Price::from("0.001"), Quantity::from("0.01")).id();
        ctx.subscriptions.active_delta_subs.insert(instrument_a);
        ctx.subscriptions.active_delta_subs.insert(instrument_b);
        ctx.subscriptions.active_quote_subs.insert(instrument_a);
        ctx.subscriptions.active_quote_subs.insert(instrument_b);

        handle_market_message(
            make_snapshot(
                market.as_str(),
                asset_a,
                &[("0.003", "10"), ("0.005", "10")],
            ),
            &ctx,
        );
        handle_market_message(
            make_snapshot(
                market.as_str(),
                asset_b,
                &[("0.993", "10"), ("0.995", "10")],
            ),
            &ctx,
        );

        while data_rx.try_recv().is_ok() {}

        let price_changes = vec![
            (asset_unknown, "0.111", PolymarketOrderSide::Buy, "1"),
            (asset_a, "0.007", PolymarketOrderSide::Buy, "20"),
            (asset_b, "0.997", PolymarketOrderSide::Buy, "20"),
            (asset_unknown, "0.222", PolymarketOrderSide::Sell, "2"),
            (asset_a, "0.005", PolymarketOrderSide::Sell, "0"),
            (asset_b, "0.995", PolymarketOrderSide::Sell, "0"),
            (asset_a, "0.009", PolymarketOrderSide::Sell, "30"),
            (asset_b, "0.999", PolymarketOrderSide::Sell, "30"),
        ]
        .into_iter()
        .map(|(asset_id, price, side, size)| PolymarketQuote {
            asset_id: Ustr::from(asset_id),
            price: price.to_string(),
            side,
            size: size.to_string(),
            hash: String::new(),
            epoch: None,
            seq: None,
            best_bid: Some(
                if asset_id == asset_a {
                    "0.007"
                } else {
                    "0.997"
                }
                .to_string(),
            ),
            best_ask: Some(
                if asset_id == asset_a {
                    "0.009"
                } else {
                    "0.999"
                }
                .to_string(),
            ),
        })
        .collect();

        handle_market_message(
            MarketWsMessage::PriceChange(PolymarketQuotes {
                market,
                price_changes,
                timestamp: "1700000003000".to_string(),
            }),
            &ctx,
        );

        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();

        let batches: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::BookDeltas(deltas)) => Some(deltas),
                _ => None,
            })
            .collect();

        let quote_instruments: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::Quote(quote)) => Some(quote.instrument_id),
                _ => None,
            })
            .collect();

        let event_sequence: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::BookDeltas(deltas)) => {
                    Some(("deltas", deltas.instrument_id))
                }
                DataEvent::Data(NautilusData::Quote(quote)) => Some(("quote", quote.instrument_id)),
                _ => None,
            })
            .collect();

        let book_a = ctx
            .subscriptions
            .order_books
            .get(&instrument_a)
            .expect("book A");
        let book_b = ctx
            .subscriptions
            .order_books
            .get(&instrument_b)
            .expect("book B");
        assert_eq!(batches.len(), 2);

        let ts_event = UnixNanos::from(1_700_000_003_000_000_000_u64);
        let ts_init_a = batches[0].ts_init;
        let ts_init_b = batches[1].ts_init;

        assert_eq!(batches[0].instrument_id, instrument_a);
        assert_eq!(batches[0].flags, RecordFlag::F_LAST as u8);
        assert_eq!(batches[0].sequence, 0);
        assert_eq!(batches[0].ts_event, ts_event);
        assert_eq!(
            batches[0].deltas,
            vec![
                OrderBookDelta::new(
                    instrument_a,
                    BookAction::Update,
                    BookOrder::new(
                        OrderSide::Buy,
                        Price::from("0.007"),
                        Quantity::from("20.00"),
                        0,
                    ),
                    0,
                    0,
                    ts_event,
                    ts_init_a,
                ),
                OrderBookDelta::new(
                    instrument_a,
                    BookAction::Delete,
                    BookOrder::new(
                        OrderSide::Sell,
                        Price::from("0.005"),
                        Quantity::from("0.00"),
                        0,
                    ),
                    0,
                    0,
                    ts_event,
                    ts_init_a,
                ),
                OrderBookDelta::new(
                    instrument_a,
                    BookAction::Update,
                    BookOrder::new(
                        OrderSide::Sell,
                        Price::from("0.009"),
                        Quantity::from("30.00"),
                        0,
                    ),
                    RecordFlag::F_LAST as u8,
                    0,
                    ts_event,
                    ts_init_a,
                ),
            ]
        );
        assert_eq!(batches[1].instrument_id, instrument_b);
        assert_eq!(batches[1].flags, RecordFlag::F_LAST as u8);
        assert_eq!(batches[1].sequence, 0);
        assert_eq!(batches[1].ts_event, ts_event);
        assert_eq!(
            batches[1].deltas,
            vec![
                OrderBookDelta::new(
                    instrument_b,
                    BookAction::Update,
                    BookOrder::new(
                        OrderSide::Buy,
                        Price::from("0.997"),
                        Quantity::from("20.00"),
                        0,
                    ),
                    0,
                    0,
                    ts_event,
                    ts_init_b,
                ),
                OrderBookDelta::new(
                    instrument_b,
                    BookAction::Delete,
                    BookOrder::new(
                        OrderSide::Sell,
                        Price::from("0.995"),
                        Quantity::from("0.00"),
                        0,
                    ),
                    0,
                    0,
                    ts_event,
                    ts_init_b,
                ),
                OrderBookDelta::new(
                    instrument_b,
                    BookAction::Update,
                    BookOrder::new(
                        OrderSide::Sell,
                        Price::from("0.999"),
                        Quantity::from("30.00"),
                        0,
                    ),
                    RecordFlag::F_LAST as u8,
                    0,
                    ts_event,
                    ts_init_b,
                ),
            ]
        );
        assert_eq!(
            event_sequence,
            vec![
                ("deltas", instrument_a),
                ("quote", instrument_a),
                ("deltas", instrument_b),
                ("quote", instrument_b),
                ("quote", instrument_a),
                ("quote", instrument_b),
            ]
        );
        assert_eq!(
            quote_instruments,
            vec![instrument_a, instrument_b, instrument_a, instrument_b]
        );
        assert_eq!(book_a.best_bid_price(), Some(Price::from("0.007")));
        assert_eq!(book_a.best_ask_price(), Some(Price::from("0.009")));
        assert_eq!(book_b.best_bid_price(), Some(Price::from("0.997")));
        assert_eq!(book_b.best_ask_price(), Some(Price::from("0.999")));
        assert!(nautilus_model::orderbook::analysis::book_check_integrity(&book_a).is_ok());
        assert!(nautilus_model::orderbook::analysis::book_check_integrity(&book_b).is_ok());
    }

    #[rstest]
    fn price_change_quotes_use_per_entry_resolved_metadata() {
        let asset_a = "0xTOKEN-META-A";
        let asset_b = Ustr::from("0xTOKEN-META-B");
        let market = Ustr::from("0xMARKET");
        let (ctx, mut data_rx) = make_ws_ctx();
        let instrument_id =
            seed_instrument(&ctx, asset_a, Price::from("0.001"), Quantity::from("0.01")).id();
        ctx.subscriptions.token_meta.insert(
            asset_b,
            TokenMeta {
                instrument_id,
                price_precision: 2,
                size_precision: 1,
                min_order_size: None,
                neg_risk: None,
            },
        );

        ctx.subscriptions.active_quote_subs.insert(instrument_id);

        handle_market_message(
            MarketWsMessage::PriceChange(PolymarketQuotes {
                market,
                price_changes: vec![
                    PolymarketQuote {
                        asset_id: Ustr::from(asset_a),
                        price: "0.501".to_string(),
                        side: PolymarketOrderSide::Buy,
                        size: "20".to_string(),
                        hash: String::new(),
                        epoch: None,
                        seq: None,
                        best_bid: Some("invalid".to_string()),
                        best_ask: Some("0.509".to_string()),
                    },
                    PolymarketQuote {
                        asset_id: asset_b,
                        price: "0.50".to_string(),
                        side: PolymarketOrderSide::Buy,
                        size: "3".to_string(),
                        hash: String::new(),
                        epoch: None,
                        seq: None,
                        best_bid: Some("0.50".to_string()),
                        best_ask: Some("0.51".to_string()),
                    },
                ],
                timestamp: "1700000003000".to_string(),
            }),
            &ctx,
        );

        let quotes = std::iter::from_fn(|| data_rx.try_recv().ok())
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::Quote(quote)) => Some(quote),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].instrument_id, instrument_id);
        assert_eq!(quotes[0].bid_price, Price::from("0.50"));
        assert_eq!(quotes[0].ask_price, Price::from("0.51"));
        assert_eq!(quotes[0].bid_size, Quantity::from("3.0"));
        assert_eq!(quotes[0].ask_size, Quantity::from("0.0"));
    }

    #[rstest]
    fn malformed_price_change_entry_preserves_other_updates(
        #[values(false, true)] effective: bool,
    ) {
        let asset_a = "0xTOKEN-BAD";
        let asset_b = "0xTOKEN-GOOD";
        let market = Ustr::from("0xMARKET");
        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = effective;
        let instrument_a =
            seed_instrument(&ctx, asset_a, Price::from("0.001"), Quantity::from("0.01")).id();
        let instrument_b =
            seed_instrument(&ctx, asset_b, Price::from("0.001"), Quantity::from("0.01")).id();
        ctx.subscriptions.active_delta_subs.insert(instrument_a);
        ctx.subscriptions.active_delta_subs.insert(instrument_b);

        handle_market_message(
            make_snapshot(
                market.as_str(),
                asset_a,
                &[("0.003", "10"), ("0.005", "10")],
            ),
            &ctx,
        );
        handle_market_message(
            make_snapshot(
                market.as_str(),
                asset_b,
                &[("0.993", "10"), ("0.995", "10")],
            ),
            &ctx,
        );

        while data_rx.try_recv().is_ok() {}

        let price_changes = vec![
            PolymarketQuote {
                asset_id: Ustr::from(asset_a),
                price: "0.004".to_string(),
                side: PolymarketOrderSide::Buy,
                size: "20".to_string(),
                hash: String::new(),
                epoch: None,
                seq: None,
                best_bid: None,
                best_ask: None,
            },
            PolymarketQuote {
                asset_id: Ustr::from(asset_b),
                price: "0.994".to_string(),
                side: PolymarketOrderSide::Buy,
                size: "20".to_string(),
                hash: String::new(),
                epoch: None,
                seq: None,
                best_bid: None,
                best_ask: None,
            },
            PolymarketQuote {
                asset_id: Ustr::from(asset_a),
                price: "invalid".to_string(),
                side: PolymarketOrderSide::Sell,
                size: "0".to_string(),
                hash: String::new(),
                epoch: None,
                seq: None,
                best_bid: None,
                best_ask: None,
            },
        ];
        handle_market_message(
            MarketWsMessage::PriceChange(PolymarketQuotes {
                market,
                price_changes,
                timestamp: "1700000003000".to_string(),
            }),
            &ctx,
        );

        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();

        let batches: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::BookDeltas(deltas)) => Some(deltas),
                _ => None,
            })
            .collect();

        let book_a = ctx
            .subscriptions
            .order_books
            .get(&instrument_a)
            .expect("book A");
        let book_b = ctx
            .subscriptions
            .order_books
            .get(&instrument_b)
            .expect("book B");

        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].instrument_id, instrument_a);
        assert_eq!(batches[0].deltas.len(), 1);
        assert_eq!(batches[0].flags, RecordFlag::F_LAST as u8);
        assert_eq!(batches[0].deltas[0].flags, RecordFlag::F_LAST as u8);
        assert_eq!(batches[1].instrument_id, instrument_b);
        assert_eq!(batches[1].deltas.len(), 1);
        assert_eq!(batches[1].flags, RecordFlag::F_LAST as u8);
        assert_eq!(batches[1].deltas[0].flags, RecordFlag::F_LAST as u8);
        assert_eq!(book_a.best_bid_price(), Some(Price::from("0.004")));
        assert_eq!(book_b.best_bid_price(), Some(Price::from("0.994")));
        assert!(!ctx.subscriptions.book_sync.book_gated(instrument_a));
    }

    #[rstest]
    fn all_malformed_price_changes_emit_no_delta_batch() {
        let asset_id = "0xTOKEN-INVALID";
        let market = Ustr::from("0xMARKET");
        let (ctx, mut data_rx) = make_ws_ctx();
        let instrument_id =
            seed_instrument(&ctx, asset_id, Price::from("0.001"), Quantity::from("0.01")).id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        // Open the delta gate so malformed levels (not gating) explain the
        // missing batch.
        handle_market_message(
            make_snapshot(
                market.as_str(),
                asset_id,
                &[("0.003", "10"), ("0.005", "10")],
            ),
            &ctx,
        );

        while data_rx.try_recv().is_ok() {}

        handle_market_message(
            MarketWsMessage::PriceChange(PolymarketQuotes {
                market,
                price_changes: vec![
                    PolymarketQuote {
                        asset_id: Ustr::from(asset_id),
                        price: "invalid".to_string(),
                        side: PolymarketOrderSide::Buy,
                        size: "20".to_string(),
                        hash: String::new(),
                        epoch: None,
                        seq: None,
                        best_bid: None,
                        best_ask: None,
                    },
                    PolymarketQuote {
                        asset_id: Ustr::from(asset_id),
                        price: "0.004".to_string(),
                        side: PolymarketOrderSide::Sell,
                        size: "invalid".to_string(),
                        hash: String::new(),
                        epoch: None,
                        seq: None,
                        best_bid: None,
                        best_ask: None,
                    },
                ],
                timestamp: "1700000003000".to_string(),
            }),
            &ctx,
        );

        let batches = collect_delta_batches(&mut data_rx);

        assert!(batches.is_empty());
    }

    #[rstest]
    #[case::matching_ask("0.52", "75.00")]
    #[case::moved_ask("0.51", "0.00")]
    fn quote_path_open_during_pending_window(#[case] prior_ask: &str, #[case] ask_size: &str) {
        let asset_id_str = "0xTOKEN8";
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
        ctx.subscriptions.book_sync.request_recovery_if_subscribed(
            &ctx.subscriptions.active_delta_subs,
            instrument_id,
            Instant::now(),
        );

        let prior = QuoteTick::new(
            instrument_id,
            Price::from("0.49"),
            Price::from(prior_ask),
            Quantity::from("100.00"),
            Quantity::from("75.00"),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        ctx.subscriptions.last_quotes.insert(instrument_id, prior);

        let pc = MarketWsMessage::PriceChange(PolymarketQuotes {
            market: Ustr::from(market),
            price_changes: vec![PolymarketQuote {
                asset_id: Ustr::from(asset_id_str),
                price: "0.50".to_string(),
                side: PolymarketOrderSide::Buy,
                size: "20".to_string(),
                hash: String::new(),
                epoch: None,
                seq: None,
                best_bid: Some("0.50".to_string()),
                best_ask: Some("0.52".to_string()),
            }],
            timestamp: "1700000003000".to_string(),
        });

        handle_market_message(pc, &ctx);

        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, DataEvent::Data(NautilusData::BookDeltas(_)))),
            "delta must be dropped while pending: {events:?}",
        );

        let emitted_quote = events
            .iter()
            .find_map(|e| match e {
                DataEvent::Data(NautilusData::Quote(q)) => Some(q),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected quote event, found: {events:?}"));

        assert_eq!(emitted_quote.bid_size, Quantity::from("20.00"));
        assert_eq!(emitted_quote.instrument_id, instrument_id);
        assert_eq!(emitted_quote.bid_price, Price::from("0.50"));
        assert_eq!(emitted_quote.ask_price, Price::from("0.52"));
        assert_eq!(emitted_quote.ask_size, Quantity::from(ask_size));
    }

    #[rstest]
    fn price_change_missing_side_quote_drops_by_default() {
        let asset_id_str = "0xTOKEN11";
        let market = "0xMARKET";

        let (ctx, mut data_rx) = make_ws_ctx();
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.001"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_quote_subs.insert(instrument_id);

        let pc = MarketWsMessage::PriceChange(PolymarketQuotes {
            market: Ustr::from(market),
            price_changes: vec![PolymarketQuote {
                asset_id: Ustr::from(asset_id_str),
                price: "0.50".to_string(),
                side: PolymarketOrderSide::Buy,
                size: "20".to_string(),
                hash: String::new(),
                epoch: None,
                seq: None,
                best_bid: Some("0.50".to_string()),
                best_ask: Some("1".to_string()),
            }],
            timestamp: "1700000003000".to_string(),
        });

        handle_market_message(pc, &ctx);

        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, DataEvent::Data(NautilusData::Quote(_)))),
            "missing ask quote must be dropped by default: {events:?}",
        );
    }

    #[rstest]
    fn price_change_missing_sides_use_current_tick_bounds_when_drop_disabled() {
        let asset_id_str = "0xTOKEN12";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.drop_quotes_missing_side = false;
        let inst = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.005"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_quote_subs.insert(instrument_id);

        let change = make_tick_change(market, asset_id_str, "0.005", "0.0025");
        handle_market_message(change, &ctx);

        while data_rx.try_recv().is_ok() {}

        let pc = make_price_change(market, asset_id_str, "0.50", "20");
        handle_market_message(pc, &ctx);

        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();

        let emitted_quote = events
            .iter()
            .find_map(|e| match e {
                DataEvent::Data(NautilusData::Quote(q)) => Some(q),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected quote event, found: {events:?}"));

        assert_eq!(emitted_quote.bid_price, Price::from("0.0025"));
        assert_eq!(emitted_quote.bid_size, Quantity::from("0.00"));
        assert_eq!(emitted_quote.ask_price, Price::from("0.9975"));
        assert_eq!(emitted_quote.ask_size, Quantity::from("0.00"));
    }

    #[rstest]
    #[case::best_bid_ask(true)]
    #[case::price_change(false)]
    fn quote_waits_for_confirmed_tick_publication(#[case] best_bid_ask: bool) {
        let asset_id_str = "0xTOKEN-GRID";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.drop_quotes_missing_side = false;
        let coarse = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let id = coarse.id();
        ctx.subscriptions.active_quote_subs.insert(id);

        let message = if best_bid_ask {
            make_best_bid_ask(market, asset_id_str, "0.5", "")
        } else {
            make_price_change(market, asset_id_str, "0.5", "20")
        };

        let subscriptions = ctx.subscriptions.clone();
        let instruments = ctx.instruments.clone();
        let data_sender = ctx.data_sender.clone();

        // A confirmed CLOB tick updates the cache and publishes under this lock
        let publication = subscriptions.book_integrity.lock();
        std::thread::scope(|scope| {
            let handler = scope.spawn(move || handle_market_message(message, &ctx));
            std::thread::sleep(StdDuration::from_millis(50));
            assert!(
                data_rx.try_recv().is_err(),
                "quote published before the tick"
            );

            let fine = rebuild_instrument_with_tick_size(
                &coarse,
                "0.001",
                UnixNanos::default(),
                UnixNanos::default(),
            )
            .unwrap();
            cache_instrument_unchecked(&instruments, &subscriptions.token_meta, &fine);
            data_sender.send(DataEvent::Data(fine.into())).unwrap();
            drop(publication);
            handler.join().unwrap();
        });

        let Ok(DataEvent::Data(NautilusData::Instrument(updated))) = data_rx.try_recv() else {
            panic!("expected instrument before quote");
        };

        assert_eq!(updated.price_increment(), Price::from("0.001"));
        let quotes = emitted_quotes(&mut data_rx);
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].ask_price, Price::from("0.999"));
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

    fn collect_delta_batches(
        data_rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) -> Vec<OrderBookDeltas> {
        std::iter::from_fn(|| data_rx.try_recv().ok())
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::BookDeltas(deltas)) => Some(*deltas),
                _ => None,
            })
            .collect()
    }

    #[rstest]
    #[case::quotes_only(false)]
    #[case::with_book(true)]
    fn price_change_burst_quote_sizes_match_their_levels(#[case] subscribe_book: bool) {
        let messages: Vec<MarketWsMessage> = serde_json::from_str(include_str!(
            "../../test_data/ws_market_price_change_crossing_burst.json"
        ))
        .unwrap();

        let MarketWsMessage::Book(opening) = &messages[0] else {
            panic!("capture must start with a book");
        };

        let asset_id = opening.asset_id;
        let (ctx, mut data_rx) = make_ws_ctx();
        let instrument = seed_instrument(
            &ctx,
            asset_id.as_str(),
            Price::from("0.001"),
            Quantity::from("0.01"),
        );
        let instrument_id = instrument.id();
        ctx.subscriptions.active_quote_subs.insert(instrument_id);
        if subscribe_book {
            ctx.subscriptions.active_delta_subs.insert(instrument_id);
        }

        let mut bids = BTreeMap::new();
        let mut asks = BTreeMap::new();
        let mut emitted = 0;
        let mut unknown = 0;

        for (index, message) in messages.into_iter().enumerate() {
            update_quote_levels(&message, asset_id, &mut bids, &mut asks);

            handle_market_message(message, &ctx);

            for quote in emitted_quotes(&mut data_rx) {
                emitted += 1;
                unknown += usize::from(quote.bid_size.is_zero() || quote.ask_size.is_zero());
                assert_eq!(quote.instrument_id, instrument_id);

                for (price, size, levels) in [
                    (quote.bid_price, quote.bid_size, &bids),
                    (quote.ask_price, quote.ask_size, &asks),
                ] {
                    if !size.is_zero() {
                        assert_eq!(
                            Some(&size.as_decimal()),
                            levels.get(&price.as_decimal()),
                            "quote at event {index}, price {price}",
                        );
                    }
                }
            }
        }

        assert_eq!(emitted, 23);
        assert_eq!(unknown, 2);
    }

    fn update_quote_levels(
        message: &MarketWsMessage,
        asset_id: Ustr,
        bids: &mut BTreeMap<rust_decimal::Decimal, rust_decimal::Decimal>,
        asks: &mut BTreeMap<rust_decimal::Decimal, rust_decimal::Decimal>,
    ) {
        match message {
            MarketWsMessage::Book(snapshot) => {
                *bids = snapshot
                    .bids
                    .iter()
                    .map(|level| {
                        (
                            level.price.parse::<rust_decimal::Decimal>().unwrap(),
                            level.size.parse::<rust_decimal::Decimal>().unwrap(),
                        )
                    })
                    .collect();

                *asks = snapshot
                    .asks
                    .iter()
                    .map(|level| {
                        (
                            level.price.parse::<rust_decimal::Decimal>().unwrap(),
                            level.size.parse::<rust_decimal::Decimal>().unwrap(),
                        )
                    })
                    .collect();
            }
            MarketWsMessage::PriceChange(batch) => {
                for change in batch
                    .price_changes
                    .iter()
                    .filter(|c| c.asset_id == asset_id)
                {
                    let levels = match change.side {
                        PolymarketOrderSide::Buy => &mut *bids,
                        PolymarketOrderSide::Sell => &mut *asks,
                    };

                    let price = change.price.parse::<rust_decimal::Decimal>().unwrap();
                    let size = change.size.parse::<rust_decimal::Decimal>().unwrap();
                    if size.is_zero() {
                        levels.remove(&price);
                    } else {
                        levels.insert(price, size);
                    }
                }
            }
            _ => panic!("unexpected captured message"),
        }
    }

    // Mainnet events captured read-only on 2026-09-29: a subscribe dump, the updates that
    // followed, and a same-timestamp burst in which a SELL remainder at 0.301 arrives before the
    // removals of the 0.311 and 0.301 bids it consumed, then the closing `book`.
    #[rstest]
    #[case::wire(false, 1)]
    #[case::effective(true, 0)]
    fn price_change_burst_prunes_levels_beyond_venue_top(
        #[case] compute_effective_deltas: bool,
        #[case] closing_batches: usize,
    ) {
        let mut messages: Vec<MarketWsMessage> = serde_json::from_str(include_str!(
            "../../test_data/ws_market_price_change_crossing_burst.json"
        ))
        .expect("captured burst should deserialize");

        let Some(MarketWsMessage::Book(closing)) = messages.pop() else {
            panic!("capture must end with the closing book");
        };

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.compute_effective_deltas = compute_effective_deltas;
        let inst = seed_instrument(
            &ctx,
            closing.asset_id.as_str(),
            Price::from("0.001"),
            Quantity::from("0.01"),
        );
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        let mut checker = BookStreamChecker::new(BookType::L2_MBP, false);
        checker.open(instrument_id);
        let crossing = messages.len() - 3;
        let mut crossing_batches = Vec::new();

        for (index, message) in messages.into_iter().enumerate() {
            handle_market_message(message, &ctx);

            for batch in collect_delta_batches(&mut data_rx) {
                assert_eq!(checker.apply(&batch), Ok(()), "event {index}");

                if index == crossing {
                    crossing_batches.push(batch);
                }
            }
        }

        let levels = |levels: &[PolymarketBookLevel]| {
            levels
                .iter()
                .map(|level| (level.price.parse().unwrap(), level.size.parse().unwrap()))
                .collect::<BTreeMap<rust_decimal::Decimal, rust_decimal::Decimal>>()
        };

        let verified = checker.verify(
            instrument_id,
            usize::MAX,
            &levels(&closing.bids),
            &levels(&closing.asks),
        );

        handle_market_message(MarketWsMessage::Book(closing), &ctx);

        let closing_emitted = collect_delta_batches(&mut data_rx);
        let closing_applied: Vec<_> = closing_emitted
            .iter()
            .map(|batch| checker.apply(batch))
            .collect();
        let ts_event = UnixNanos::from(1_790_658_827_000_000_000_u64);

        let actual: Vec<_> = crossing_batches
            .iter()
            .flat_map(|batch| &batch.deltas)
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
                )
            })
            .collect();

        assert_eq!(crossing_batches.len(), 1);
        assert_eq!(
            actual,
            vec![
                (
                    instrument_id,
                    BookAction::Update,
                    Some(OrderSide::Sell),
                    Price::from("0.301"),
                    Quantity::from("45.83"),
                    0,
                    0,
                    0,
                    ts_event,
                ),
                (
                    instrument_id,
                    BookAction::Delete,
                    Some(OrderSide::Buy),
                    Price::from("0.311"),
                    Quantity::from("0.00"),
                    0,
                    0,
                    0,
                    ts_event,
                ),
                (
                    instrument_id,
                    BookAction::Delete,
                    Some(OrderSide::Buy),
                    Price::from("0.301"),
                    Quantity::from("0.00"),
                    0,
                    RecordFlag::F_LAST as u8,
                    0,
                    ts_event,
                ),
            ]
        );
        assert!(
            crossing_batches[0]
                .deltas
                .iter()
                .all(|delta| delta.ts_init == crossing_batches[0].ts_init)
        );
        assert_eq!(verified, Ok(()));
        assert_eq!(closing_applied, vec![Ok(()); closing_batches]);
    }

    // Every Polymarket price change also carries the complement asset's entry, listed last here, so
    // each asset must prune against its own reported top.
    #[rstest]
    #[case::bid_side_cross(
        ("0.30", PolymarketOrderSide::Sell, "7", Some("0.29"), Some("0.30")),
        vec![
            (BookAction::Update, OrderSide::Sell, "0.30", "7.00"),
            (BookAction::Delete, OrderSide::Buy, "0.31", "0.00"),
            (BookAction::Delete, OrderSide::Buy, "0.30", "0.00"),
        ],
        false,
    )]
    #[case::ask_side_cross(
        ("0.34", PolymarketOrderSide::Buy, "3", Some("0.34"), Some("0.35")),
        vec![
            (BookAction::Update, OrderSide::Buy, "0.34", "3.00"),
            (BookAction::Delete, OrderSide::Sell, "0.33", "0.00"),
            (BookAction::Delete, OrderSide::Sell, "0.34", "0.00"),
        ],
        false,
    )]
    #[case::locked_book(
        ("0.31", PolymarketOrderSide::Sell, "2", Some("0.30"), Some("0.31")),
        vec![(BookAction::Update, OrderSide::Sell, "0.31", "2.00")],
        false,
    )]
    #[case::invalid_top(
        ("0.30", PolymarketOrderSide::Sell, "7", Some("invalid"), Some("0.30")),
        vec![(BookAction::Update, OrderSide::Sell, "0.30", "7.00")],
        true,
    )]
    #[case::missing_top(
        ("0.30", PolymarketOrderSide::Sell, "7", None, None),
        vec![(BookAction::Update, OrderSide::Sell, "0.30", "7.00")],
        true,
    )]
    fn price_change_prunes_levels_beyond_own_asset_top(
        #[case] change: (&str, PolymarketOrderSide, &str, Option<&str>, Option<&str>),
        #[case] expected: Vec<(BookAction, OrderSide, &str, &str)>,
        #[case] crossed: bool,
    ) {
        let market = "0xMARKET";
        let asset_id = "0xTOKEN_PRUNE";
        let complement_id = "0xTOKEN_PRUNE_COMPLEMENT";
        let (ctx, mut data_rx) = make_ws_ctx();
        let instrument_id =
            seed_instrument(&ctx, asset_id, Price::from("0.01"), Quantity::from("0.01")).id();
        let complement = seed_instrument(
            &ctx,
            complement_id,
            Price::from("0.01"),
            Quantity::from("0.01"),
        )
        .id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);
        ctx.subscriptions.active_delta_subs.insert(complement);

        handle_market_message(
            make_snapshot(
                market,
                asset_id,
                &[
                    ("0.29", "4"),
                    ("0.30", "10"),
                    ("0.31", "20"),
                    ("0.33", "5"),
                    ("0.34", "6"),
                    ("0.35", "7"),
                ],
            ),
            &ctx,
        );
        handle_market_message(
            make_snapshot(
                market,
                complement_id,
                &[
                    ("0.65", "4"),
                    ("0.66", "10"),
                    ("0.67", "20"),
                    ("0.69", "5"),
                    ("0.70", "6"),
                    ("0.71", "7"),
                ],
            ),
            &ctx,
        );

        while data_rx.try_recv().is_ok() {}

        let quote = |asset: &str,
                     (price, side, size, best_bid, best_ask): (
            &str,
            PolymarketOrderSide,
            &str,
            Option<&str>,
            Option<&str>,
        )| PolymarketQuote {
            asset_id: Ustr::from(asset),
            price: price.to_string(),
            side,
            size: size.to_string(),
            hash: String::new(),
            epoch: None,
            seq: None,
            best_bid: best_bid.map(str::to_string),
            best_ask: best_ask.map(str::to_string),
        };

        handle_market_message(
            MarketWsMessage::PriceChange(PolymarketQuotes {
                market: Ustr::from(market),
                price_changes: vec![
                    quote(asset_id, change),
                    quote(
                        complement_id,
                        (
                            "0.68",
                            PolymarketOrderSide::Buy,
                            "1",
                            Some("0.68"),
                            Some("0.69"),
                        ),
                    ),
                ],
                timestamp: "1700000002000".to_string(),
            }),
            &ctx,
        );

        let deltas_for = |batches: &[OrderBookDeltas], id: InstrumentId| {
            batches
                .iter()
                .filter(|batch| batch.instrument_id == id)
                .flat_map(|batch| &batch.deltas)
                .map(|delta| {
                    (
                        delta.action,
                        delta.order.side,
                        delta.order.price,
                        delta.order.size,
                        delta.flags,
                    )
                })
                .collect::<Vec<_>>()
        };

        let batches = collect_delta_batches(&mut data_rx);
        let last = expected.len() - 1;
        let expected = expected
            .into_iter()
            .enumerate()
            .map(|(index, (action, side, price, size))| {
                let flags = if index == last {
                    RecordFlag::F_LAST as u8
                } else {
                    0
                };

                (
                    action,
                    Some(side),
                    Price::from(price),
                    Quantity::from(size),
                    flags,
                )
            })
            .collect::<Vec<_>>();

        let book = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("book entry");
        assert_eq!(deltas_for(&batches, instrument_id), expected);
        assert_eq!(
            deltas_for(&batches, complement),
            vec![(
                BookAction::Update,
                Some(OrderSide::Buy),
                Price::from("0.68"),
                Quantity::from("1.00"),
                RecordFlag::F_LAST as u8,
            )]
        );
        assert_eq!(is_crossed(&book), crossed);
    }

    #[rstest]
    fn wire_mode_rejects_stale_books_and_preserves_best_bid_ask_sizes() {
        let asset_id = "0xTOKEN_WIRE_BOOK";
        let market = "0xMARKET";
        let (ctx, mut data_rx, instrument_id) = quote_context(asset_id);
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        handle_market_message(
            make_snapshot(
                market,
                asset_id,
                &[
                    ("0.49", "100"),
                    ("0.50", "200"),
                    ("0.52", "300"),
                    ("0.53", "400"),
                ],
            ),
            &ctx,
        );
        handle_market_message(make_price_change(market, asset_id, "0.51", "50"), &ctx);

        while data_rx.try_recv().is_ok() {}

        let mut stale_snapshot = make_snapshot(
            market,
            asset_id,
            &[("0.48", "20"), ("0.50", "5"), ("0.53", "6"), ("0.54", "12")],
        );

        let MarketWsMessage::Book(snapshot) = &mut stale_snapshot else {
            unreachable!("make_snapshot must return a book message");
        };

        snapshot.timestamp = "1700000001000".to_string();
        handle_market_message(stale_snapshot, &ctx);
        let snapshot_batches = collect_delta_batches(&mut data_rx);

        let MarketWsMessage::PriceChange(mut stale_change) =
            make_price_change(market, asset_id, "0.49", "7")
        else {
            unreachable!("make_price_change must return a price change message");
        };

        stale_change.timestamp = "1700000000500".to_string();
        handle_market_message(MarketWsMessage::PriceChange(stale_change), &ctx);

        let MarketWsMessage::PriceChange(mut later_change) =
            make_price_change(market, asset_id, "0.47", "1")
        else {
            unreachable!("make_price_change must return a price change message");
        };

        later_change.timestamp = "1700000004000".to_string();
        handle_market_message(MarketWsMessage::PriceChange(later_change), &ctx);
        let change_batches = collect_delta_batches(&mut data_rx);

        ctx.subscriptions.last_quotes.insert(
            instrument_id,
            QuoteTick::new(
                instrument_id,
                Price::from("0.50"),
                Price::from("0.54"),
                Quantity::from("12.00"),
                Quantity::from("13.00"),
                UnixNanos::from(1_700_000_002_000_000_000_u64),
                UnixNanos::default(),
            ),
        );
        handle_market_message(make_best_bid_ask(market, asset_id, "0.50", "0.53"), &ctx);
        let quotes = emitted_quotes(&mut data_rx);

        let book = ctx
            .subscriptions
            .order_books
            .get(&instrument_id)
            .expect("wire mode keeps a book");
        assert_eq!(
            snapshot_batches
                .iter()
                .map(|batch| batch.deltas.len())
                .collect::<Vec<_>>(),
            Vec::<usize>::new()
        );
        assert_eq!(
            change_batches
                .iter()
                .map(|batch| batch.deltas.len())
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(quotes.len(), 1, "expected one quote, found: {quotes:?}");
        assert_eq!(quotes[0].bid_price, Price::from("0.50"));
        assert_eq!(quotes[0].ask_price, Price::from("0.53"));
        assert_eq!(quotes[0].bid_size, Quantity::from("12.00"));
        assert_eq!(quotes[0].ask_size, Quantity::from("0.00"));
        assert_eq!(
            book.bids_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![
                ("0.51".parse().unwrap(), "50".parse().unwrap()),
                ("0.50".parse().unwrap(), "200".parse().unwrap()),
                ("0.49".parse().unwrap(), "100".parse().unwrap()),
                ("0.47".parse().unwrap(), "1".parse().unwrap()),
            ]
        );
        assert_eq!(
            book.asks_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![
                ("0.52".parse().unwrap(), "300".parse().unwrap()),
                ("0.53".parse().unwrap(), "400".parse().unwrap()),
            ]
        );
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
    #[tokio::test]
    async fn price_change_before_snapshot_requests_recovery_and_suppresses_deltas() {
        let (mut ctx, mut data_rx) = make_ws_ctx();
        let asset_id = "0xTOKEN_RECOVER";
        let market = "0xMARKET";
        let inst = seed_instrument(&ctx, asset_id, Price::from("0.01"), Quantity::from("1"));
        let instrument_id = inst.id();
        ctx.subscriptions.active_delta_subs.insert(instrument_id);

        // Keep the recovery-owned replacement send routable like production.
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.subscriptions.ws_client =
            crate::websocket::pool::PolymarketMarketPoolHandle::test_single_shard(
                ws_tx,
                &[asset_id],
            );

        handle_market_message(make_price_change(market, asset_id, "0.50", "20"), &ctx);

        assert!(
            data_rx.try_recv().is_err(),
            "deltas before snapshot must be suppressed"
        );
        assert!(ctx.subscriptions.book_sync.book_gated(instrument_id));
        assert!(ctx.subscriptions.active_delta_subs.contains(&instrument_id));
        assert!(
            ctx.subscriptions
                .book_sync
                .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, instrument_id)
                .is_none(),
            "first delta must own recovery"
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
}
