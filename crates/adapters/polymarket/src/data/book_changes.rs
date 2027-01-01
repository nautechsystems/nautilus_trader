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

//! Incremental WebSocket price-change, best-bid-ask, and quote-grid dispatch for the Polymarket
//! data client.

use ahash::AHashMap;
use dashmap::mapref::one::Ref;
use nautilus_common::{
    live::{dst::time::Instant, sender::EventSender},
    messages::DataEvent,
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{BookOrder, Data as NautilusData, OrderBookDelta, OrderBookDeltas, QuoteTick},
    enums::{BookAction, OrderSide, RecordFlag},
    identifiers::InstrumentId,
    instruments::Instrument,
    orderbook::OrderBook,
    types::{Price, Quantity},
};

use super::{
    dispatch::{WsMessageContext, is_terminal_condition, lookup_token_meta, start_book_recovery},
    instruments::TokenMeta,
};
use crate::{
    book::{
        BookSequenceOutcome,
        integrity::{BookIntegrity, BookPosition, price_off_grid},
    },
    websocket::{
        messages::{PolymarketBestBidAsk, PolymarketQuote, PolymarketQuotes},
        parse::{
            parse_book_delta_with_price, parse_price, parse_quantity,
            parse_quote_from_best_bid_ask, parse_quote_from_price_change, parse_timestamp_ms,
        },
    },
};

pub(super) fn handle_price_changes(quotes: &PolymarketQuotes, ctx: &WsMessageContext) {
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
    let quote_mismatch = |state: &BookIntegrity| {
        state.quote_tick_mismatch(
            ts_event,
            change.best_bid.as_deref(),
            change.best_ask.as_deref(),
        )
    };

    if integrity.get(&instrument_id).is_some_and(quote_mismatch)
        || ctx
            .subscriptions
            .last_snapshot_ticks
            .get(&instrument_id)
            .is_some_and(|state| quote_mismatch(&state))
    {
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

pub(super) fn handle_best_bid_ask(bba: &PolymarketBestBidAsk, ctx: &WsMessageContext) {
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

pub(super) fn emit_quote_if_changed(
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

    let last = subscriptions.last_snapshot_ticks.get_mut(&instrument_id);
    if let Some(last) = &last {
        last.discard_retired_changes(changes);
    }

    let selected = select_sequenced_changes(changes, state, true);

    if let Some(mut last) = last {
        last.preserve_publishers(state);
    }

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

pub(super) fn publish_book_deltas(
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

    let tick = if sequenced {
        let Some(grid) = quote_grid(ctx, instrument_id) else {
            anyhow::bail!("No instrument for sequenced book changes");
        };

        Some(grid.price_increment.as_decimal())
    } else {
        state.reseed_tick(ts_event).or_else(|| {
            ctx.subscriptions
                .last_snapshot_ticks
                .get(&instrument_id)?
                .reseed_tick(ts_event)
        })
    };

    let mut parsed = Vec::with_capacity(changes.len());
    let mut off_grid = false;

    for quote in changes {
        match parse_book_delta_with_price(
            quote,
            instrument_id,
            meta.price_precision,
            meta.size_precision,
            ts_event,
            ts_init,
        ) {
            Ok((price_dec, delta)) => {
                if tick.is_some_and(|tick| price_off_grid(price_dec, tick)) {
                    if sequenced {
                        anyhow::bail!("Sequenced book changes do not match the current tick");
                    }

                    off_grid = true;
                }

                parsed.push(delta);
            }
            Err(e) if sequenced || state.snapshot_verified() => return Err(e),
            Err(e) => log::error!("Failed to parse book delta for {instrument_id}: {e}"),
        }
    }

    if off_grid {
        return Ok(None);
    }

    let Some(last) = parsed.last_mut() else {
        return Ok(None);
    };

    last.flags |= RecordFlag::F_LAST as u8;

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

pub(super) fn comparison_book(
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

    if !is_locked_or_crossed(book) {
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
            log::warn!("Book for {instrument_id} locked or crossed with an invalid venue top: {e}");
            return deltas;
        }
    };

    if !is_crossed(book) {
        // A one-sided top is a normal boundary state, but it cannot confirm which lock side is stale
        let (Some(bid), Some(ask)) = (best_bid, best_ask) else {
            return deltas;
        };

        if !is_coherent_lock_top(book, bid, ask) {
            log::warn!("Book for {instrument_id} locked with an incoherent venue top");
            return deltas;
        }
    }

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

    if is_locked_or_crossed(book) {
        log::warn!("Book for {instrument_id} remains locked or crossed at the venue top");
    }

    OrderBookDeltas::new(instrument_id, batch)
}

pub(super) fn is_crossed(book: &OrderBook) -> bool {
    matches!(
        (book.best_bid_price(), book.best_ask_price()),
        (Some(bid), Some(ask)) if bid > ask
    )
}

// A same-price side flip leaves the lock price on one side of a reported bid below the ask, so
// deleting beyond that top keeps the incoming level
fn is_coherent_lock_top(book: &OrderBook, best_bid: Price, best_ask: Price) -> bool {
    best_bid < best_ask
        && book
            .best_bid_price()
            .is_some_and(|lock| lock == best_bid || lock == best_ask)
}

fn is_locked_or_crossed(book: &OrderBook) -> bool {
    matches!(
        (book.best_bid_price(), book.best_ask_price()),
        (Some(bid), Some(ask)) if bid >= ask
    )
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, hint::black_box, time::Duration as StdDuration};

    use criterion::{BatchSize, Criterion, Throughput};
    use indexmap::IndexMap;
    use nautilus_common::{live::dst::time::Instant, messages::DataEvent};
    use nautilus_core::UnixNanos;
    use nautilus_live::book::{conformance::BookStreamChecker, recovery::BookRecoveryOutcome};
    use nautilus_model::{
        data::{BookOrder, Data as NautilusData, OrderBookDelta},
        enums::{BookAction, BookType, OrderSide, RecordFlag},
        identifiers::InstrumentId,
        instruments::Instrument,
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use serde_json::{Value, to_value};
    use ustr::Ustr;

    use super::{
        super::{
            dispatch::{handle_book_reconnect, handle_market_message},
            test_fixtures::*,
        },
        *,
    };
    use crate::{
        common::enums::PolymarketOrderSide,
        websocket::{
            error::PolymarketWsError,
            handler::{CycleMarketOutcome, HandlerCommand},
            messages::{MarketWsMessage, PolymarketBookLevel},
            parse::parse_book_deltas,
        },
    };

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
        (Some("0.29"), Some("0.30")),
    )]
    #[case::ask_side_cross(
        ("0.34", PolymarketOrderSide::Buy, "3", Some("0.34"), Some("0.35")),
        vec![
            (BookAction::Update, OrderSide::Buy, "0.34", "3.00"),
            (BookAction::Delete, OrderSide::Sell, "0.33", "0.00"),
            (BookAction::Delete, OrderSide::Sell, "0.34", "0.00"),
        ],
        (Some("0.34"), Some("0.35")),
    )]
    #[case::locked_book(
        ("0.31", PolymarketOrderSide::Sell, "2", Some("0.30"), Some("0.31")),
        vec![
            (BookAction::Update, OrderSide::Sell, "0.31", "2.00"),
            (BookAction::Delete, OrderSide::Buy, "0.31", "0.00"),
        ],
        (Some("0.30"), Some("0.31")),
    )]
    #[case::locked_book_ask_side(
        ("0.33", PolymarketOrderSide::Buy, "2", Some("0.33"), Some("0.34")),
        vec![
            (BookAction::Update, OrderSide::Buy, "0.33", "2.00"),
            (BookAction::Delete, OrderSide::Sell, "0.33", "0.00"),
        ],
        (Some("0.33"), Some("0.34")),
    )]
    #[case::locked_book_empty_bid_side(
        ("0.31", PolymarketOrderSide::Sell, "2", Some("0"), Some("0.31")),
        vec![
            (BookAction::Update, OrderSide::Sell, "0.31", "2.00"),
            (BookAction::Delete, OrderSide::Buy, "0.31", "0.00"),
            (BookAction::Delete, OrderSide::Buy, "0.30", "0.00"),
            (BookAction::Delete, OrderSide::Buy, "0.29", "0.00"),
        ],
        (None, Some("0.31")),
    )]
    #[case::locked_book_empty_ask_side(
        ("0.33", PolymarketOrderSide::Buy, "2", Some("0.33"), Some("1")),
        vec![
            (BookAction::Update, OrderSide::Buy, "0.33", "2.00"),
            (BookAction::Delete, OrderSide::Sell, "0.33", "0.00"),
            (BookAction::Delete, OrderSide::Sell, "0.34", "0.00"),
            (BookAction::Delete, OrderSide::Sell, "0.35", "0.00"),
        ],
        (Some("0.33"), None),
    )]
    #[case::locked_equal_top(
        ("0.31", PolymarketOrderSide::Sell, "2", Some("0.31"), Some("0.31")),
        vec![(BookAction::Update, OrderSide::Sell, "0.31", "2.00")],
        (Some("0.31"), Some("0.31")),
    )]
    #[case::locked_crossed_top(
        ("0.31", PolymarketOrderSide::Sell, "2", Some("0.36"), Some("0.34")),
        vec![(BookAction::Update, OrderSide::Sell, "0.31", "2.00")],
        (Some("0.31"), Some("0.31")),
    )]
    #[case::locked_top_without_lock_price(
        ("0.31", PolymarketOrderSide::Sell, "2", Some("0.30"), Some("0.33")),
        vec![(BookAction::Update, OrderSide::Sell, "0.31", "2.00")],
        (Some("0.31"), Some("0.31")),
    )]
    #[case::locked_one_sided_top(
        ("0.31", PolymarketOrderSide::Sell, "2", None, Some("0.31")),
        vec![(BookAction::Update, OrderSide::Sell, "0.31", "2.00")],
        (Some("0.31"), Some("0.31")),
    )]
    #[case::invalid_top(
        ("0.30", PolymarketOrderSide::Sell, "7", Some("invalid"), Some("0.30")),
        vec![(BookAction::Update, OrderSide::Sell, "0.30", "7.00")],
        (Some("0.31"), Some("0.30")),
    )]
    #[case::missing_top(
        ("0.30", PolymarketOrderSide::Sell, "7", None, None),
        vec![(BookAction::Update, OrderSide::Sell, "0.30", "7.00")],
        (Some("0.31"), Some("0.30")),
    )]

    fn price_change_prunes_levels_beyond_own_asset_top(
        #[case] change: (&str, PolymarketOrderSide, &str, Option<&str>, Option<&str>),
        #[case] expected: Vec<(BookAction, OrderSide, &str, &str)>,
        #[case] expected_top: (Option<&str>, Option<&str>),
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
        assert_eq!(book.best_bid_price(), expected_top.0.map(Price::from));
        assert_eq!(book.best_ask_price(), expected_top.1.map(Price::from));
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
}
