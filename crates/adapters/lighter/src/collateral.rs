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

//! Adapter-local collateral accounting for Lighter binary option markets.
//!
//! Lighter retains one unified `AccountType::Margin` account (`reported = true`)
//! across perpetuals, spot, and binary options, and does not deduct resting
//! binary option order reserves from `user_stats.available_balance` or
//! `account_all_assets.locked_balance`. Shared `MarginAccount` / `RiskEngine`
//! margin checks are side-agnostic (`P * Q * margin_init / leverage`) and do
//! not model NO-side `(F - P) * Q` funding or per-market resting-order netting,
//! so `BinaryOption` instruments keep `margin_init = 0` and this ledger
//! enforces Lighter's per-market reserve rules pre-sign before nonce allocation.

use std::sync::atomic::{AtomicUsize, Ordering};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_common::cache::fifo::FifoCacheMap;
use nautilus_core::UUID4;
use nautilus_model::{
    enums::OrderSide,
    events::AccountState,
    identifiers::{ClientOrderId, InstrumentId, VenueOrderId},
    types::Currency,
};
use parking_lot::Mutex;
use rust_decimal::Decimal;

use crate::{http::models::LighterBinaryOptionPosition, websocket::messages::AccountStream};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CollateralOrderKey {
    Local(ClientOrderId),
    External(VenueOrderId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CollateralCreateReservation {
    pub(crate) client_order_id: ClientOrderId,
    pub(crate) instrument_id: InstrumentId,
    pub(crate) market_id: i64,
    pub(crate) side: OrderSide,
    pub(crate) quantity: Decimal,
    pub(crate) price: Decimal,
    pub(crate) full_payout: Decimal,
    pub(crate) is_resting: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CollateralModifyReservation {
    pub(crate) client_order_id: ClientOrderId,
    pub(crate) venue_order_id: Option<VenueOrderId>,
    pub(crate) command_id: UUID4,
    pub(crate) instrument_id: InstrumentId,
    pub(crate) market_id: i64,
    pub(crate) side: OrderSide,
    pub(crate) current_leaves_qty: Decimal,
    pub(crate) current_price: Decimal,
    pub(crate) new_leaves_qty: Decimal,
    pub(crate) new_price: Decimal,
    pub(crate) full_payout: Decimal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CollateralOrderUpdate {
    pub(crate) key: CollateralOrderKey,
    pub(crate) venue_order_id: Option<VenueOrderId>,
    pub(crate) market_id: i64,
    pub(crate) side: OrderSide,
    pub(crate) remaining_qty: Decimal,
    pub(crate) price: Decimal,
    pub(crate) full_payout: Decimal,
    pub(crate) order_version: Option<u64>,
    pub(crate) updated_at_ns: u64,
    pub(crate) is_resting: bool,
    pub(crate) is_open: bool,
}

#[derive(Debug, Default)]
pub(crate) struct BinaryOptionCollateralLedger {
    inner: Mutex<CollateralInner>,
    active_orders: AtomicUsize,
}

impl BinaryOptionCollateralLedger {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn update_account_state(&self, state: &AccountState) {
        let usdc = Currency::USDC();
        let free = state
            .balances
            .iter()
            .find(|balance| balance.currency == usdc)
            .map_or(Decimal::ZERO, |balance| balance.free.as_decimal());
        self.inner.lock().venue_free_usdc = Some(free.max(Decimal::ZERO));
    }

    pub(crate) fn clear_account_state(&self) {
        self.inner.lock().venue_free_usdc = None;
    }

    pub(crate) fn apply_positions(
        &self,
        positions: &[LighterBinaryOptionPosition],
        is_snapshot: bool,
    ) {
        self.apply_positions_with_skipped(positions, is_snapshot, &[]);
    }

    pub(crate) fn apply_positions_with_skipped(
        &self,
        positions: &[LighterBinaryOptionPosition],
        is_snapshot: bool,
        skipped_market_ids: &[i64],
    ) {
        let mut inner = self.inner.lock();
        inner.positions_malformed_snapshot = false;
        let mut affected = AHashSet::with_capacity(positions.len());
        if is_snapshot {
            clear_snapshot_positions(&mut inner, skipped_market_ids, &mut affected);
        }

        for pos in positions {
            apply_position_entry(&mut inner, pos, &mut affected);
        }

        for market_id in affected {
            let _ = recompute_market(&mut inner, market_id);
        }
    }

    pub(crate) fn invalidate_positions(&self, is_snapshot: bool) {
        let mut inner = self.inner.lock();
        if is_snapshot {
            inner.positions_malformed_snapshot = true;
        }

        let mut affected = AHashSet::new();
        clear_snapshot_positions(&mut inner, &[], &mut affected);

        for market_id in affected {
            let _ = recompute_market(&mut inner, market_id);
        }
    }

    pub(crate) fn reset_for_reconnect(&self) {
        let mut inner = self.inner.lock();
        inner.venue_free_usdc = None;
        inner.pending_reconnect_streams = RECONNECT_REQUIRED_STREAMS;
        inner.positions_malformed_snapshot = false;

        let mut affected = AHashSet::new();
        clear_snapshot_positions(&mut inner, &[], &mut affected);

        let external_keys: Vec<(CollateralOrderKey, i64)> = inner
            .order_markets
            .iter()
            .filter_map(|(&key, &market_id)| {
                matches!(key, CollateralOrderKey::External(_)).then_some((key, market_id))
            })
            .collect();

        for (key, market_id) in external_keys {
            remove_order_locked(&mut inner, key, market_id);
            affected.remove(&market_id);
        }

        for market_id in affected {
            let _ = recompute_market(&mut inner, market_id);
        }

        self.sync_active_count(&inner);
    }

    pub(crate) fn mark_stream_synced(&self, stream: AccountStream) {
        let bit = reconnect_stream_bit(stream);
        if bit == 0 {
            return;
        }

        let mut inner = self.inner.lock();
        inner.pending_reconnect_streams &= !bit;
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "read by binary option settlement and cost checks in follow-up work"
        )
    )]
    pub(crate) fn position_entry_quote(&self, market_id: i64) -> Option<Decimal> {
        let inner = self.inner.lock();
        inner
            .markets
            .get(&market_id)
            .filter(|market| !market.position.is_zero())
            .map(|market| market.entry_quote)
    }

    pub(crate) fn reconcile_open_orders_snapshot(
        &self,
        present_keys: &AHashSet<CollateralOrderKey>,
        present_venue_ids: &AHashSet<VenueOrderId>,
    ) {
        if self.active_orders.load(Ordering::Acquire) == 0 {
            return;
        }

        let mut inner = self.inner.lock();

        let stale_keys: Vec<(CollateralOrderKey, i64)> = inner
            .markets
            .iter()
            .flat_map(|(&market_id, market)| {
                market.orders.iter().filter_map(move |(&key, order)| {
                    if order.kind != CollateralOrderKind::Resting {
                        return None;
                    }

                    // Preserve unconfirmed local creates until their sendTx/delayed probe resolves
                    if matches!(key, CollateralOrderKey::Local(_)) && order.venue_order_id.is_none()
                    {
                        return None;
                    }

                    let present = present_keys.contains(&key)
                        || order
                            .venue_order_id
                            .is_some_and(|voi| present_venue_ids.contains(&voi));
                    (!present).then_some((key, market_id))
                })
            })
            .collect();

        let mut affected_markets = AHashSet::new();

        for (key, market_id) in stale_keys {
            detach_order_locked(&mut inner, key, market_id);
            affected_markets.insert(market_id);
        }

        for market_id in affected_markets {
            let _ = recompute_market(&mut inner, market_id);
        }

        self.sync_active_count(&inner);
    }

    pub(crate) fn clear_external_orders(&self) {
        if self.active_orders.load(Ordering::Acquire) == 0 {
            return;
        }

        let mut inner = self.inner.lock();

        let external_keys: Vec<(CollateralOrderKey, i64)> = inner
            .order_markets
            .iter()
            .filter_map(|(&key, &market_id)| {
                matches!(key, CollateralOrderKey::External(_)).then_some((key, market_id))
            })
            .collect();

        for (key, market_id) in external_keys {
            remove_order_locked(&mut inner, key, market_id);
        }

        self.sync_active_count(&inner);
    }

    pub(crate) fn reserve_create(
        &self,
        request: CollateralCreateReservation,
    ) -> anyhow::Result<()> {
        validate_order_terms(
            request.quantity,
            request.price,
            request.full_payout,
            request.instrument_id,
        )?;

        let key = CollateralOrderKey::Local(request.client_order_id);

        let entry = CollateralOrder {
            market_id: request.market_id,
            side: request.side,
            quantity: request.quantity,
            price: request.price,
            full_payout: request.full_payout,
            kind: if request.is_resting {
                CollateralOrderKind::Resting
            } else {
                CollateralOrderKind::Immediate
            },
            venue_order_id: None,
            order_version: None,
            updated_at_ns: 0,
            pending_modify: None,
        };

        let mut inner = self.inner.lock();
        check_reconnect_ready(
            inner.pending_reconnect_streams,
            inner.positions_malformed_snapshot,
            request.instrument_id,
        )?;
        inner.terminal_orders.remove(&key);
        let required_before = inner.total_required;
        let previous = insert_order_raw(&mut inner, key, entry);
        commit_or_rollback_market(
            &mut inner,
            request.market_id,
            required_before,
            request.instrument_id,
            |inner| {
                restore_order_raw(inner, key, request.market_id, previous);
                let _ = recompute_market(inner, request.market_id);
            },
        )?;

        self.sync_active_count(&inner);
        Ok(())
    }

    pub(crate) fn reserve_modify(
        &self,
        request: CollateralModifyReservation,
    ) -> anyhow::Result<()> {
        validate_order_terms(
            request.new_leaves_qty,
            request.new_price,
            request.full_payout,
            request.instrument_id,
        )?;

        let local_key = CollateralOrderKey::Local(request.client_order_id);
        let mut inner = self.inner.lock();
        check_reconnect_ready(
            inner.pending_reconnect_streams,
            inner.positions_malformed_snapshot,
            request.instrument_id,
        )?;
        let setup = prepare_modify_target(&mut inner, request, local_key)?;
        let required_before = inner.total_required;

        let pending = PendingModifyCollateral {
            command_id: request.command_id,
            quantity: request.new_leaves_qty,
            price: request.new_price,
        };

        if let Some(existing) = inner
            .markets
            .get_mut(&setup.target_market)
            .and_then(|m| m.orders.get_mut(&local_key))
        {
            existing.pending_modify = Some(pending);
            if existing.venue_order_id.is_none()
                && let Some(voi) = request.venue_order_id
            {
                existing.venue_order_id = Some(voi);
                inner.venue_keys.insert(voi, local_key);
            }
        } else {
            let order = CollateralOrder {
                market_id: request.market_id,
                side: request.side,
                quantity: request.new_leaves_qty,
                price: request.new_price,
                full_payout: request.full_payout,
                kind: CollateralOrderKind::Resting,
                venue_order_id: request.venue_order_id,
                order_version: None,
                updated_at_ns: 0,
                pending_modify: Some(pending),
            };

            insert_order_raw(&mut inner, local_key, order);
        }

        commit_or_rollback_market(
            &mut inner,
            setup.target_market,
            required_before,
            request.instrument_id,
            |inner| rollback_modify_setup(inner, local_key, setup),
        )?;

        self.sync_active_count(&inner);
        Ok(())
    }

    pub(crate) fn rollback_modify(&self, client_order_id: &ClientOrderId, command_id: UUID4) {
        self.clear_pending_modify_if(client_order_id, Some(command_id));
    }

    pub(crate) fn clear_pending_modify(&self, client_order_id: &ClientOrderId) {
        self.clear_pending_modify_if(client_order_id, None);
    }

    fn clear_pending_modify_if(&self, client_order_id: &ClientOrderId, command_id: Option<UUID4>) {
        if self.active_orders.load(Ordering::Acquire) == 0 {
            return;
        }

        let key = CollateralOrderKey::Local(*client_order_id);
        let mut inner = self.inner.lock();

        let Some(&market_id) = inner.order_markets.get(&key) else {
            return;
        };

        if let Some(order) = inner
            .markets
            .get_mut(&market_id)
            .and_then(|m| m.orders.get_mut(&key))
            && order
                .pending_modify
                .is_some_and(|pending| command_id.is_none_or(|id| pending.command_id == id))
        {
            order.pending_modify = None;
            let _ = recompute_market(&mut inner, market_id);
        }
    }

    pub(crate) fn release_local_order(&self, client_order_id: &ClientOrderId) {
        if self.active_orders.load(Ordering::Acquire) == 0 {
            return;
        }

        let mut inner = self.inner.lock();
        self.remove_key_and_sync(&mut inner, CollateralOrderKey::Local(*client_order_id));
    }

    pub(crate) fn release_external_order(&self, venue_order_id: &VenueOrderId) {
        if self.active_orders.load(Ordering::Acquire) == 0 {
            return;
        }

        let mut inner = self.inner.lock();
        let key = inner
            .venue_keys
            .get(venue_order_id)
            .copied()
            .unwrap_or(CollateralOrderKey::External(*venue_order_id));
        self.remove_key_and_sync(&mut inner, key);
    }

    fn remove_key_and_sync(&self, inner: &mut CollateralInner, key: CollateralOrderKey) {
        if let Some(market_id) = inner.order_markets.get(&key).copied() {
            remove_order_locked(inner, key, market_id);
            self.sync_active_count(inner);
        }
    }

    pub(crate) fn apply_order_update(&self, update: CollateralOrderUpdate) {
        let mut inner = self.inner.lock();

        let effective_key = match update.key {
            CollateralOrderKey::External(voi) => {
                inner.venue_keys.get(&voi).copied().unwrap_or(update.key)
            }
            local => local,
        };

        let update = CollateralOrderUpdate {
            key: effective_key,
            ..update
        };

        let (prior, external_to_remove) = peek_prior_order_for_update(&inner, update);
        if is_stale_open_order_update(prior, update) {
            return;
        }

        if !update.is_open || update.remaining_qty <= Decimal::ZERO {
            record_terminal_order_locked(&mut inner, update, external_to_remove);
            self.sync_active_count(&inner);
            return;
        }

        // Reject stale open REST/WS rows for orders already observed terminal
        if is_terminal_order(&inner, update) {
            return;
        }

        if !update.is_resting || !has_valid_resting_terms(update) {
            // IOC and market orders fund at fill time and never rest on the book
            return;
        }

        if let Some((ext_key, ext_mid)) = external_to_remove {
            remove_order_locked(&mut inner, ext_key, ext_mid);
        }

        let pending_modify = prior.and_then(|prev| {
            prev.pending_modify.filter(|pending| {
                pending.quantity != update.remaining_qty || pending.price != update.price
            })
        });

        let order_version = normalize_order_version(prior.and_then(|o| o.order_version))
            .max(normalize_order_version(update.order_version));
        let venue_order_id = update
            .venue_order_id
            .or_else(|| prior.and_then(|o| o.venue_order_id));

        let updated_at_ns = prior.map_or(update.updated_at_ns, |o| {
            o.updated_at_ns.max(update.updated_at_ns)
        });

        let previous_market = inner.order_markets.get(&update.key).copied();
        insert_order_raw(
            &mut inner,
            update.key,
            CollateralOrder {
                market_id: update.market_id,
                side: update.side,
                quantity: update.remaining_qty,
                price: update.price,
                full_payout: update.full_payout,
                kind: CollateralOrderKind::Resting,
                venue_order_id,
                order_version,
                updated_at_ns,
                pending_modify,
            },
        );

        if let Some(prev_mid) = previous_market
            && prev_mid != update.market_id
        {
            let _ = recompute_market(&mut inner, prev_mid);
        }

        let _ = recompute_market(&mut inner, update.market_id);
        self.sync_active_count(&inner);
    }

    fn sync_active_count(&self, inner: &CollateralInner) {
        self.active_orders
            .store(inner.order_markets.len(), Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollateralOrderKind {
    Resting,
    Immediate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingModifyCollateral {
    command_id: UUID4,
    quantity: Decimal,
    price: Decimal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CollateralOrder {
    market_id: i64,
    side: OrderSide,
    quantity: Decimal,
    price: Decimal,
    full_payout: Decimal,
    kind: CollateralOrderKind,
    venue_order_id: Option<VenueOrderId>,
    order_version: Option<u64>,
    updated_at_ns: u64,
    pending_modify: Option<PendingModifyCollateral>,
}

#[derive(Debug, Default)]
struct MarketCollateral {
    position: Decimal,
    entry_quote: Decimal,
    orders: AHashMap<CollateralOrderKey, CollateralOrder>,
    required: Decimal,
}

const RECONNECT_STREAM_ORDERS: u8 = 1 << 0;
const RECONNECT_STREAM_POSITIONS: u8 = 1 << 1;
const RECONNECT_STREAM_ASSETS: u8 = 1 << 2;
const RECONNECT_STREAM_USER_STATS: u8 = 1 << 3;
const RECONNECT_REQUIRED_STREAMS: u8 = RECONNECT_STREAM_ORDERS
    | RECONNECT_STREAM_POSITIONS
    | RECONNECT_STREAM_ASSETS
    | RECONNECT_STREAM_USER_STATS;

const fn reconnect_stream_bit(stream: AccountStream) -> u8 {
    match stream {
        AccountStream::Orders => RECONNECT_STREAM_ORDERS,
        AccountStream::Positions => RECONNECT_STREAM_POSITIONS,
        AccountStream::Assets => RECONNECT_STREAM_ASSETS,
        AccountStream::UserStats => RECONNECT_STREAM_USER_STATS,
        AccountStream::Trades => 0,
    }
}

fn check_reconnect_ready(
    pending_reconnect_streams: u8,
    positions_malformed_snapshot: bool,
    instrument_id: InstrumentId,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        pending_reconnect_streams == 0,
        "Lighter binary option collateral state is still syncing after reconnect for {instrument_id}",
    );
    anyhow::ensure!(
        !positions_malformed_snapshot,
        "Lighter binary option position snapshot was malformed; awaiting valid positions for {instrument_id}",
    );
    Ok(())
}

const TERMINAL_ORDER_CACHE_CAPACITY: usize = 4_096;

#[derive(Debug)]
struct CollateralInner {
    venue_free_usdc: Option<Decimal>,
    pending_reconnect_streams: u8,
    positions_malformed_snapshot: bool,
    markets: AHashMap<i64, MarketCollateral>,
    order_markets: AHashMap<CollateralOrderKey, i64>,
    venue_keys: AHashMap<VenueOrderId, CollateralOrderKey>,
    terminal_orders: FifoCacheMap<CollateralOrderKey, (), TERMINAL_ORDER_CACHE_CAPACITY>,
    total_required: Decimal,
}

impl Default for CollateralInner {
    fn default() -> Self {
        Self {
            venue_free_usdc: None,
            pending_reconnect_streams: 0,
            positions_malformed_snapshot: false,
            markets: AHashMap::new(),
            order_markets: AHashMap::new(),
            venue_keys: AHashMap::new(),
            terminal_orders: FifoCacheMap::new(),
            total_required: Decimal::ZERO,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct MarketExposure {
    full_payout: Decimal,
    resting_buy_cost: Decimal,
    resting_sell_cost: Decimal,
    ioc_buy_qty: Decimal,
    ioc_buy_cost: Decimal,
    ioc_sell_qty: Decimal,
    ioc_sell_cost: Decimal,
}

#[derive(Clone, Copy, Debug)]
struct ModifyTargetSetup {
    target_market: i64,
    previous_entry: Option<CollateralOrder>,
    promoted_external: Option<(VenueOrderId, i64, CollateralOrder)>,
    seeded_new: bool,
}

fn clear_snapshot_positions(
    inner: &mut CollateralInner,
    skipped_market_ids: &[i64],
    affected: &mut AHashSet<i64>,
) {
    for (&market_id, market) in &mut inner.markets {
        if skipped_market_ids.contains(&market_id) {
            continue;
        }

        if !market.position.is_zero() || !market.entry_quote.is_zero() {
            market.position = Decimal::ZERO;
            market.entry_quote = Decimal::ZERO;
            affected.insert(market_id);
        }
    }
}

fn apply_position_entry(
    inner: &mut CollateralInner,
    pos: &LighterBinaryOptionPosition,
    affected: &mut AHashSet<i64>,
) {
    if (pos.sign != 1 && pos.sign != -1)
        || pos.size < Decimal::ZERO
        || pos.entry_quote < Decimal::ZERO
    {
        return;
    }

    let signed = if pos.size.is_zero() {
        Decimal::ZERO
    } else {
        Decimal::from(pos.sign) * pos.size
    };

    let entry_quote = if signed.is_zero() {
        Decimal::ZERO
    } else {
        pos.entry_quote
    };

    if signed.is_zero() && !inner.markets.contains_key(&pos.market_id) {
        return;
    }

    let market = inner.markets.entry(pos.market_id).or_default();
    if market.position != signed || market.entry_quote != entry_quote {
        market.position = signed;
        market.entry_quote = entry_quote;
        affected.insert(pos.market_id);
    }
}

fn peek_prior_order_for_update(
    inner: &CollateralInner,
    update: CollateralOrderUpdate,
) -> (Option<CollateralOrder>, Option<(CollateralOrderKey, i64)>) {
    let existing = inner
        .order_markets
        .get(&update.key)
        .copied()
        .and_then(|mid| inner.markets.get(&mid))
        .and_then(|m| m.orders.get(&update.key).copied());

    let external = if matches!(update.key, CollateralOrderKey::Local(_)) {
        update.venue_order_id.and_then(|voi| {
            let ext_key = CollateralOrderKey::External(voi);
            let ext_mid = inner.order_markets.get(&ext_key).copied()?;
            let ext_order = inner.markets.get(&ext_mid)?.orders.get(&ext_key).copied()?;
            Some((ext_key, ext_mid, ext_order))
        })
    } else {
        None
    };

    let prior = existing.or_else(|| external.map(|(_, _, order)| order));
    let external_to_remove = external.map(|(ext_key, ext_mid, _)| (ext_key, ext_mid));
    (prior, external_to_remove)
}

fn normalize_order_version(order_version: Option<u64>) -> Option<u64> {
    order_version.filter(|&version| version > 0)
}

fn is_stale_open_order_update(
    prior: Option<CollateralOrder>,
    update: CollateralOrderUpdate,
) -> bool {
    if !update.is_open {
        return false;
    }

    let Some(prev) = prior else {
        return false;
    };

    if let (Some(prev_ver), Some(next_ver)) = (
        normalize_order_version(prev.order_version),
        normalize_order_version(update.order_version),
    ) && next_ver != prev_ver
    {
        return next_ver < prev_ver;
    }

    prev.updated_at_ns > 0 && update.updated_at_ns > 0 && update.updated_at_ns < prev.updated_at_ns
}

fn has_valid_resting_terms(update: CollateralOrderUpdate) -> bool {
    update.full_payout > Decimal::ZERO
        && update.price > Decimal::ZERO
        && update.price < update.full_payout
}

fn prepare_modify_target(
    inner: &mut CollateralInner,
    request: CollateralModifyReservation,
    local_key: CollateralOrderKey,
) -> anyhow::Result<ModifyTargetSetup> {
    let promoted_external = if inner.order_markets.contains_key(&local_key) {
        None
    } else {
        request.venue_order_id.and_then(|voi| {
            let ext_key = CollateralOrderKey::External(voi);
            let ext_market = inner.order_markets.remove(&ext_key)?;
            let mut order = inner
                .markets
                .get_mut(&ext_market)
                .and_then(|m| m.orders.remove(&ext_key))?;

            if inner.venue_keys.get(&voi) == Some(&ext_key) {
                inner.venue_keys.remove(&voi);
            }

            order.venue_order_id = Some(voi);
            Some((voi, ext_market, order))
        })
    };

    let mut seeded_new = false;

    if let Some((_, ext_market, existing)) = promoted_external {
        insert_order_raw(inner, local_key, existing);

        if ext_market != request.market_id {
            let _ = recompute_market(inner, ext_market);
        }

        let _ = recompute_market(inner, existing.market_id);
    } else if !inner.order_markets.contains_key(&local_key)
        && request.current_leaves_qty > Decimal::ZERO
        && request.current_price > Decimal::ZERO
        && request.current_price < request.full_payout
    {
        seeded_new = true;

        let seeded = CollateralOrder {
            market_id: request.market_id,
            side: request.side,
            quantity: request.current_leaves_qty,
            price: request.current_price,
            full_payout: request.full_payout,
            kind: CollateralOrderKind::Resting,
            venue_order_id: request.venue_order_id,
            order_version: None,
            updated_at_ns: 0,
            pending_modify: None,
        };

        insert_order_raw(inner, local_key, seeded);

        if let Err(e) = recompute_market(inner, request.market_id) {
            remove_order_locked(inner, local_key, request.market_id);
            return Err(e);
        }
    }

    let target_market = inner
        .order_markets
        .get(&local_key)
        .copied()
        .unwrap_or(request.market_id);
    let previous_entry = inner
        .markets
        .get(&target_market)
        .and_then(|m| m.orders.get(&local_key).copied());

    Ok(ModifyTargetSetup {
        target_market,
        previous_entry,
        promoted_external,
        seeded_new,
    })
}

fn order_venue_id(key: CollateralOrderKey, order: CollateralOrder) -> Option<VenueOrderId> {
    order.venue_order_id.or(match key {
        CollateralOrderKey::External(voi) => Some(voi),
        CollateralOrderKey::Local(_) => None,
    })
}

fn insert_order_raw(
    inner: &mut CollateralInner,
    key: CollateralOrderKey,
    order: CollateralOrder,
) -> Option<(i64, CollateralOrder)> {
    let previous = inner
        .order_markets
        .insert(key, order.market_id)
        .and_then(|old_mid| {
            inner
                .markets
                .get_mut(&old_mid)
                .and_then(|m| m.orders.remove(&key))
                .map(|old_order| (old_mid, old_order))
        });

    if let Some((_, old_order)) = previous
        && let Some(old_voi) = order_venue_id(key, old_order)
        && inner.venue_keys.get(&old_voi) == Some(&key)
    {
        inner.venue_keys.remove(&old_voi);
    }

    if let Some(voi) = order_venue_id(key, order) {
        inner.venue_keys.insert(voi, key);
    }

    inner
        .markets
        .entry(order.market_id)
        .or_default()
        .orders
        .insert(key, order);
    previous
}

fn commit_or_rollback_market(
    inner: &mut CollateralInner,
    market_id: i64,
    required_before: Decimal,
    instrument_id: InstrumentId,
    rollback: impl FnOnce(&mut CollateralInner),
) -> anyhow::Result<()> {
    let required_after = match recompute_market(inner, market_id) {
        Ok(()) => inner.total_required,
        Err(e) => {
            rollback(inner);
            return Err(e);
        }
    };

    if required_after > Decimal::ZERO
        && let Err(e) = check_free_balance(
            inner.venue_free_usdc,
            required_before,
            required_after,
            instrument_id,
        )
    {
        rollback(inner);
        return Err(e);
    }

    Ok(())
}

fn restore_order_raw(
    inner: &mut CollateralInner,
    key: CollateralOrderKey,
    inserted_market_id: i64,
    previous: Option<(i64, CollateralOrder)>,
) {
    detach_order_locked(inner, key, inserted_market_id);

    if let Some((old_mid, old_order)) = previous {
        insert_order_raw(inner, key, old_order);

        if old_mid != inserted_market_id {
            let _ = recompute_market(inner, old_mid);
        }
    }
}

fn detach_order_locked(inner: &mut CollateralInner, key: CollateralOrderKey, market_id: i64) {
    inner.order_markets.remove(&key);

    if let Some(removed) = inner
        .markets
        .get_mut(&market_id)
        .and_then(|market| market.orders.remove(&key))
        && let Some(voi) = order_venue_id(key, removed)
        && inner.venue_keys.get(&voi) == Some(&key)
    {
        inner.venue_keys.remove(&voi);
    }
}

fn remove_order_locked(inner: &mut CollateralInner, key: CollateralOrderKey, market_id: i64) {
    detach_order_locked(inner, key, market_id);
    let _ = recompute_market(inner, market_id);
}

fn record_terminal_order_locked(
    inner: &mut CollateralInner,
    update: CollateralOrderUpdate,
    external_to_remove: Option<(CollateralOrderKey, i64)>,
) {
    inner.terminal_orders.insert(update.key, ());

    if let Some(voi) = update.venue_order_id {
        inner
            .terminal_orders
            .insert(CollateralOrderKey::External(voi), ());
    }

    if let Some((ext_key, ext_mid)) = external_to_remove {
        remove_order_locked(inner, ext_key, ext_mid);
    }

    if let Some(existing_market) = inner.order_markets.get(&update.key).copied() {
        remove_order_locked(inner, update.key, existing_market);
    }
}

fn is_terminal_order(inner: &CollateralInner, update: CollateralOrderUpdate) -> bool {
    inner.terminal_orders.contains_key(&update.key)
        || update.venue_order_id.is_some_and(|voi| {
            inner
                .terminal_orders
                .contains_key(&CollateralOrderKey::External(voi))
        })
}

fn rollback_modify_setup(
    inner: &mut CollateralInner,
    local_key: CollateralOrderKey,
    setup: ModifyTargetSetup,
) {
    if let Some((voi, ext_market, original)) = setup.promoted_external {
        remove_order_locked(inner, local_key, setup.target_market);
        insert_order_raw(inner, CollateralOrderKey::External(voi), original);
        let _ = recompute_market(inner, ext_market);
    } else if setup.seeded_new {
        remove_order_locked(inner, local_key, setup.target_market);
    } else if let Some(prev) = setup.previous_entry {
        insert_order_raw(inner, local_key, prev);
        let _ = recompute_market(inner, setup.target_market);
    } else {
        remove_order_locked(inner, local_key, setup.target_market);
    }
}

fn recompute_market(inner: &mut CollateralInner, market_id: i64) -> anyhow::Result<()> {
    let (old_required, new_required, should_prune) = match inner.markets.get(&market_id) {
        Some(market) => {
            let new_req = compute_market_required(market)?;
            let prune = market.orders.is_empty() && market.position.is_zero();
            (market.required, new_req, prune)
        }
        None => return Ok(()),
    };

    let next_total = inner
        .total_required
        .checked_sub(old_required)
        .and_then(|v| v.checked_add(new_required))
        .context("binary option total collateral overflow")?;

    if should_prune {
        inner.markets.remove(&market_id);
    } else if let Some(market) = inner.markets.get_mut(&market_id) {
        market.required = new_required;
    }

    inner.total_required = next_total;
    Ok(())
}

fn validate_order_terms(
    quantity: Decimal,
    price: Decimal,
    full_payout: Decimal,
    instrument_id: InstrumentId,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        quantity > Decimal::ZERO,
        "binary option collateral quantity must be positive for {instrument_id}, was {quantity}",
    );
    anyhow::ensure!(
        full_payout > Decimal::ZERO,
        "binary option full payout must be positive for {instrument_id}, was {full_payout}",
    );
    anyhow::ensure!(
        price > Decimal::ZERO && price < full_payout,
        "binary option price `{price}` must be strictly inside (0, {full_payout}) for {instrument_id}",
    );
    Ok(())
}

fn check_free_balance(
    venue_free_usdc: Option<Decimal>,
    required_before: Decimal,
    required_after: Decimal,
    instrument_id: InstrumentId,
) -> anyhow::Result<()> {
    let free = venue_free_usdc.ok_or_else(|| {
        anyhow::anyhow!(
            "Lighter USDC account balance unavailable for binary option collateral check on {instrument_id}",
        )
    })?;

    if required_after > free {
        let delta = (required_after - required_before).max(Decimal::ZERO);
        anyhow::bail!(
            "insufficient Lighter USDC collateral for {instrument_id}: required {required_after} USDC exceeds free balance {free} USDC (additional {delta} USDC)",
        );
    }

    Ok(())
}

fn binary_option_order_cost(
    side: OrderSide,
    quantity: Decimal,
    price: Decimal,
    full_payout: Decimal,
) -> anyhow::Result<Decimal> {
    let unit_cost = match side {
        OrderSide::Buy => price,
        OrderSide::Sell => full_payout
            .checked_sub(price)
            .context("binary option sell unit cost overflow")?,
    };

    unit_cost
        .checked_mul(quantity)
        .context("binary option order cost overflow")
}

fn compute_market_required(market: &MarketCollateral) -> anyhow::Result<Decimal> {
    if market.orders.is_empty() {
        return Ok(Decimal::ZERO);
    }

    let mut exposure = MarketExposure::default();
    for order in market.orders.values() {
        accumulate_order_exposure(&mut exposure, *order)?;
    }

    let held_yes = market.position.max(Decimal::ZERO);
    let held_no = (-market.position).max(Decimal::ZERO);

    market_required_collateral(exposure, held_yes, held_no)
}

fn accumulate_order_exposure(
    exposure: &mut MarketExposure,
    order: CollateralOrder,
) -> anyhow::Result<()> {
    let base_cost =
        binary_option_order_cost(order.side, order.quantity, order.price, order.full_payout)?;

    if exposure.full_payout.is_zero() {
        exposure.full_payout = order.full_payout;
    }

    match order.kind {
        CollateralOrderKind::Resting => {
            let effective_cost = match order.pending_modify {
                Some(pending) => {
                    let pending_cost = binary_option_order_cost(
                        order.side,
                        pending.quantity,
                        pending.price,
                        order.full_payout,
                    )?;
                    base_cost.max(pending_cost)
                }
                None => base_cost,
            };

            match order.side {
                OrderSide::Buy => {
                    exposure.resting_buy_cost = exposure
                        .resting_buy_cost
                        .checked_add(effective_cost)
                        .context("binary option resting buy cost overflow")?;
                }
                OrderSide::Sell => {
                    exposure.resting_sell_cost = exposure
                        .resting_sell_cost
                        .checked_add(effective_cost)
                        .context("binary option resting sell cost overflow")?;
                }
            }
        }
        CollateralOrderKind::Immediate => match order.side {
            OrderSide::Buy => {
                exposure.ioc_buy_qty = exposure
                    .ioc_buy_qty
                    .checked_add(order.quantity)
                    .context("binary option immediate buy quantity overflow")?;
                exposure.ioc_buy_cost = exposure
                    .ioc_buy_cost
                    .checked_add(base_cost)
                    .context("binary option immediate buy cost overflow")?;
            }
            OrderSide::Sell => {
                exposure.ioc_sell_qty = exposure
                    .ioc_sell_qty
                    .checked_add(order.quantity)
                    .context("binary option immediate sell quantity overflow")?;
                exposure.ioc_sell_cost = exposure
                    .ioc_sell_cost
                    .checked_add(base_cost)
                    .context("binary option immediate sell cost overflow")?;
            }
        },
    }

    Ok(())
}

fn resting_reserve_for(
    resting_buy_cost: Decimal,
    resting_sell_cost: Decimal,
    held_yes: Decimal,
    held_no: Decimal,
    full_payout: Decimal,
) -> anyhow::Result<Decimal> {
    let no_offset = held_no
        .checked_mul(full_payout)
        .context("binary option NO share payout overflow")?;
    let yes_offset = held_yes
        .checked_mul(full_payout)
        .context("binary option YES share payout overflow")?;
    let buy_reserve = resting_buy_cost
        .checked_sub(no_offset)
        .context("binary option buy reserve overflow")?;
    let sell_reserve = resting_sell_cost
        .checked_sub(yes_offset)
        .context("binary option sell reserve overflow")?;

    Ok(Decimal::ZERO.max(buy_reserve).max(sell_reserve))
}

fn immediate_outcome_collateral(
    exposure: MarketExposure,
    held_yes: Decimal,
    held_no: Decimal,
    side: OrderSide,
) -> anyhow::Result<Decimal> {
    let (ioc_qty, ioc_cost, held_opposite) = match side {
        OrderSide::Buy => (exposure.ioc_buy_qty, exposure.ioc_buy_cost, held_no),
        OrderSide::Sell => (exposure.ioc_sell_qty, exposure.ioc_sell_cost, held_yes),
    };

    if ioc_qty <= Decimal::ZERO {
        return Ok(Decimal::ZERO);
    }

    let closed_opposite = ioc_qty.min(held_opposite);
    let opened_same = ioc_qty - closed_opposite;
    let closed_payout = closed_opposite
        .checked_mul(exposure.full_payout)
        .context("binary option immediate fill payout overflow")?;
    let cash_spent = ioc_cost
        .checked_sub(closed_payout)
        .context("binary option immediate fill cash overflow")?;

    let (next_yes, next_no) = match side {
        OrderSide::Buy => (
            held_yes
                .checked_add(opened_same)
                .context("binary option post-buy YES shares overflow")?,
            held_no - closed_opposite,
        ),
        OrderSide::Sell => (
            held_yes - closed_opposite,
            held_no
                .checked_add(opened_same)
                .context("binary option post-sell NO shares overflow")?,
        ),
    };

    let rest_after = resting_reserve_for(
        exposure.resting_buy_cost,
        exposure.resting_sell_cost,
        next_yes,
        next_no,
        exposure.full_payout,
    )?;

    cash_spent
        .checked_add(rest_after)
        .context("binary option immediate fill total overflow")
}

fn prefill_immediate_cash(
    ioc_qty: Decimal,
    ioc_cost: Decimal,
    held_opposite: Decimal,
    full_payout: Decimal,
) -> anyhow::Result<Decimal> {
    if ioc_qty <= Decimal::ZERO {
        return Ok(Decimal::ZERO);
    }

    let closed_payout = ioc_qty
        .min(held_opposite)
        .checked_mul(full_payout)
        .context("binary option prefill immediate payout overflow")?;
    let cash = ioc_cost
        .checked_sub(closed_payout)
        .context("binary option prefill immediate cash overflow")?;

    Ok(cash.max(Decimal::ZERO))
}

fn market_required_collateral(
    exposure: MarketExposure,
    held_yes: Decimal,
    held_no: Decimal,
) -> anyhow::Result<Decimal> {
    let resting_reserve = resting_reserve_for(
        exposure.resting_buy_cost,
        exposure.resting_sell_cost,
        held_yes,
        held_no,
        exposure.full_payout,
    )?;
    let buy_outcome = immediate_outcome_collateral(exposure, held_yes, held_no, OrderSide::Buy)?;
    let sell_outcome = immediate_outcome_collateral(exposure, held_yes, held_no, OrderSide::Sell)?;

    let prefill_buy = prefill_immediate_cash(
        exposure.ioc_buy_qty,
        exposure.ioc_buy_cost,
        held_no,
        exposure.full_payout,
    )?;
    let prefill_sell = prefill_immediate_cash(
        exposure.ioc_sell_qty,
        exposure.ioc_sell_cost,
        held_yes,
        exposure.full_payout,
    )?;
    let prefill_required = resting_reserve
        .checked_add(prefill_buy)
        .and_then(|v| v.checked_add(prefill_sell))
        .context("binary option prefill collateral overflow")?;

    Ok(resting_reserve
        .max(buy_outcome)
        .max(sell_outcome)
        .max(prefill_required))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        enums::AccountType,
        identifiers::AccountId,
        types::{AccountBalance, Money},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    impl BinaryOptionCollateralLedger {
        fn commit_modify(
            &self,
            client_order_id: &ClientOrderId,
            remaining_qty: Decimal,
            price: Decimal,
        ) {
            let key = CollateralOrderKey::Local(*client_order_id);
            let mut inner = self.inner.lock();

            let Some(&market_id) = inner.order_markets.get(&key) else {
                return;
            };

            if remaining_qty <= Decimal::ZERO {
                remove_order_locked(&mut inner, key, market_id);
                self.sync_active_count(&inner);
                return;
            }

            if let Some(order) = inner
                .markets
                .get_mut(&market_id)
                .and_then(|m| m.orders.get_mut(&key))
            {
                order.quantity = remaining_qty;
                order.price = price;
                order.pending_modify = None;
                let _ = recompute_market(&mut inner, market_id);
            }
        }

        fn market_required(&self, market_id: i64) -> Decimal {
            let inner = self.inner.lock();
            inner
                .markets
                .get(&market_id)
                .map_or(Decimal::ZERO, |m| m.required)
        }

        fn total_required(&self) -> Decimal {
            self.inner.lock().total_required
        }
    }

    fn account_state_usdc(free: &str) -> AccountState {
        let usdc = Currency::USDC();
        let amount = Money::from(format!("{free} USDC"));
        let balance = AccountBalance::new(amount, Money::zero(usdc), amount);

        AccountState::new(
            AccountId::from("LIGHTER-001"),
            AccountType::Margin,
            vec![balance],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
    }

    fn instrument_id(market_id: i64) -> InstrumentId {
        InstrumentId::from(format!("ETH-UPDOWN-5M-1-{market_id}-BO.LIGHTER"))
    }

    fn bo_pos(market_id: i64, sign: i8, size: Decimal) -> LighterBinaryOptionPosition {
        LighterBinaryOptionPosition {
            market_id,
            sign,
            size,
            entry_quote: Decimal::ZERO,
            avg_entry_price: Decimal::ZERO,
        }
    }

    fn create_reservation(
        cloid: &str,
        market_id: i64,
        side: OrderSide,
        quantity: Decimal,
        price: Decimal,
        full_payout: Decimal,
        is_resting: bool,
    ) -> CollateralCreateReservation {
        CollateralCreateReservation {
            client_order_id: ClientOrderId::from(cloid),
            instrument_id: instrument_id(market_id),
            market_id,
            side,
            quantity,
            price,
            full_payout,
            is_resting,
        }
    }

    fn modify_reservation(
        cloid: ClientOrderId,
        command_id: UUID4,
        market_id: i64,
        side: OrderSide,
        current: (Decimal, Decimal),
        next: (Decimal, Decimal),
    ) -> CollateralModifyReservation {
        CollateralModifyReservation {
            client_order_id: cloid,
            venue_order_id: None,
            command_id,
            instrument_id: instrument_id(market_id),
            market_id,
            side,
            current_leaves_qty: current.0,
            current_price: current.1,
            new_leaves_qty: next.0,
            new_price: next.1,
            full_payout: dec!(1),
        }
    }

    #[rstest]
    fn opening_buy_and_sell_at_065_require_65_and_35_usdc() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("65.00"));

        ledger
            .reserve_create(create_reservation(
                "O-BUY",
                4206,
                OrderSide::Buy,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(65));

        ledger.release_local_order(&ClientOrderId::from("O-BUY"));
        assert_eq!(ledger.total_required(), dec!(0));

        ledger.update_account_state(&account_state_usdc("35.00"));
        ledger
            .reserve_create(create_reservation(
                "O-SELL",
                4206,
                OrderSide::Sell,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(35));
    }

    #[rstest]
    fn opening_buy_and_sell_scale_with_custom_full_payout() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("100.00"));

        ledger
            .reserve_create(create_reservation(
                "O-SELL",
                4206,
                OrderSide::Sell,
                dec!(10),
                dec!(6.50),
                dec!(10),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(35));
    }

    #[rstest]
    fn competing_resting_orders_net_to_max_side_per_market_and_sum_across_markets() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("100.00"));

        ledger
            .reserve_create(create_reservation(
                "M1-BUY",
                1,
                OrderSide::Buy,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        ledger
            .reserve_create(create_reservation(
                "M1-SELL",
                1,
                OrderSide::Sell,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(1), dec!(65));

        ledger
            .reserve_create(create_reservation(
                "M2-SELL",
                2,
                OrderSide::Sell,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(2), dec!(35));
        assert_eq!(ledger.total_required(), dec!(100));

        let err = ledger
            .reserve_create(create_reservation(
                "M3-BUY",
                3,
                OrderSide::Buy,
                dec!(1),
                dec!(0.50),
                dec!(1),
                true,
            ))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("insufficient Lighter USDC collateral")
        );
        assert_eq!(ledger.total_required(), dec!(100));
    }

    #[rstest]
    fn reducing_and_reversing_exposure_offset_by_held_shares_times_full_payout() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("5.00"));
        ledger.apply_positions(&[bo_pos(4206, 1, dec!(100))], true);

        ledger
            .reserve_create(create_reservation(
                "O-REDUCE",
                4206,
                OrderSide::Sell,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(0));
        ledger.release_local_order(&ClientOrderId::from("O-REDUCE"));

        ledger
            .reserve_create(create_reservation(
                "O-REV-ZERO",
                4206,
                OrderSide::Sell,
                dec!(200),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(0));
        ledger.release_local_order(&ClientOrderId::from("O-REV-ZERO"));

        ledger
            .reserve_create(create_reservation(
                "O-REV-5",
                4206,
                OrderSide::Sell,
                dec!(300),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(5));
        ledger.release_local_order(&ClientOrderId::from("O-REV-5"));

        let err = ledger
            .reserve_create(create_reservation(
                "O-REV-OVER",
                4206,
                OrderSide::Sell,
                dec!(310),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("insufficient Lighter USDC collateral")
        );
    }

    #[rstest]
    fn ioc_and_market_orders_fund_at_fill_time_and_do_not_persist_in_resting_reserve() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("100.00"));

        ledger
            .reserve_create(create_reservation(
                "O-REST",
                4206,
                OrderSide::Buy,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(65));

        ledger
            .reserve_create(create_reservation(
                "O-IOC-1",
                4206,
                OrderSide::Buy,
                dec!(50),
                dec!(0.65),
                dec!(1),
                false,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(97.5));

        let err = ledger
            .reserve_create(create_reservation(
                "O-IOC-2",
                4206,
                OrderSide::Buy,
                dec!(10),
                dec!(0.65),
                dec!(1),
                false,
            ))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("insufficient Lighter USDC collateral")
        );

        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::Local(ClientOrderId::from("O-IOC-1")),
            venue_order_id: None,
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(0),
            price: dec!(0.65),
            full_payout: dec!(1),
            order_version: None,
            updated_at_ns: 0,
            is_resting: false,
            is_open: false,
        });

        assert_eq!(ledger.market_required(4206), dec!(65));
    }

    #[rstest]
    fn concurrent_submissions_atomically_enforce_free_balance_without_overcommitting() {
        let ledger = Arc::new(BinaryOptionCollateralLedger::new());
        ledger.update_account_state(&account_state_usdc("100.00"));
        let barrier = Arc::new(Barrier::new(8));

        let mut handles = Vec::new();

        for idx in 0..8 {
            let ledger = Arc::clone(&ledger);
            let barrier = Arc::clone(&barrier);

            handles.push(std::thread::spawn(move || {
                barrier.wait();
                ledger.reserve_create(create_reservation(
                    &format!("O-CONC-{idx}"),
                    4206,
                    OrderSide::Buy,
                    dec!(100),
                    dec!(0.65),
                    dec!(1),
                    true,
                ))
            }));
        }

        let admitted = handles
            .into_iter()
            .map(|handle| handle.join().unwrap().is_ok())
            .filter(|&ok| ok)
            .count();

        assert_eq!(admitted, 1);
        assert_eq!(ledger.total_required(), dec!(65));
    }

    #[rstest]
    fn modify_tracks_worst_case_pending_cost_and_releases_on_commit_or_rollback() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("80.00"));
        let cloid = ClientOrderId::from("O-MOD");

        ledger
            .reserve_create(create_reservation(
                "O-MOD",
                4206,
                OrderSide::Buy,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(65));

        let cmd_over = UUID4::new();
        let err = ledger
            .reserve_modify(modify_reservation(
                cloid,
                cmd_over,
                4206,
                OrderSide::Buy,
                (dec!(100), dec!(0.65)),
                (dec!(100), dec!(0.85)),
            ))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("insufficient Lighter USDC collateral")
        );
        assert_eq!(ledger.market_required(4206), dec!(65));

        let cmd_up = UUID4::new();
        ledger
            .reserve_modify(modify_reservation(
                cloid,
                cmd_up,
                4206,
                OrderSide::Buy,
                (dec!(100), dec!(0.65)),
                (dec!(100), dec!(0.75)),
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(75));

        ledger.rollback_modify(&cloid, cmd_up);
        assert_eq!(ledger.market_required(4206), dec!(65));

        let cmd_down = UUID4::new();
        ledger
            .reserve_modify(modify_reservation(
                cloid,
                cmd_down,
                4206,
                OrderSide::Buy,
                (dec!(100), dec!(0.65)),
                (dec!(50), dec!(0.65)),
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(65));

        ledger.commit_modify(&cloid, dec!(50), dec!(0.65));
        assert_eq!(ledger.market_required(4206), dec!(32.5));
    }

    #[rstest]
    fn missing_account_state_denies_opening_order_but_allows_zero_reserve_reduce() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.apply_positions(&[bo_pos(4206, 1, dec!(100))], true);

        ledger
            .reserve_create(create_reservation(
                "O-REDUCE",
                4206,
                OrderSide::Sell,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        ledger.release_local_order(&ClientOrderId::from("O-REDUCE"));

        let err = ledger
            .reserve_create(create_reservation(
                "O-OPEN",
                4206,
                OrderSide::Buy,
                dec!(10),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap_err();
        assert!(err.to_string().contains("balance unavailable"));
    }

    #[rstest]
    fn no_position_offsets_buy_orders_and_snapshot_clears_stale_market_position() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("30.00"));
        ledger.apply_positions(&[bo_pos(4206, -1, dec!(100))], true);

        // 100 NO shares held -> 100 USDC offset on buy side: 200 @ 0.65 buy costs 130 - 100 = 30 USDC
        ledger
            .reserve_create(create_reservation(
                "O-BUY-REV",
                4206,
                OrderSide::Buy,
                dec!(200),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(30));
        ledger.release_local_order(&ClientOrderId::from("O-BUY-REV"));

        // Empty snapshot clears stale position on 4206
        ledger.apply_positions(&[], true);
        let err = ledger
            .reserve_create(create_reservation(
                "O-BUY-POST-SNAP",
                4206,
                OrderSide::Buy,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("insufficient Lighter USDC collateral")
        );
    }

    #[rstest]
    fn external_resting_order_promotes_on_modify_and_restores_on_insufficient_collateral() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("70.00"));
        let voi = VenueOrderId::from("ext-7701");

        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi),
            venue_order_id: Some(voi),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.65),
            full_payout: dec!(1),
            order_version: None,
            updated_at_ns: 0,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(4206), dec!(65));

        let cloid = ClientOrderId::from("O-EXT-MOD");
        let cmd_over = UUID4::new();

        let err = ledger
            .reserve_modify(CollateralModifyReservation {
                client_order_id: cloid,
                venue_order_id: Some(voi),
                command_id: cmd_over,
                instrument_id: instrument_id(4206),
                market_id: 4206,
                side: OrderSide::Buy,
                current_leaves_qty: dec!(100),
                current_price: dec!(0.65),
                new_leaves_qty: dec!(100),
                new_price: dec!(0.75),
                full_payout: dec!(1),
            })
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("insufficient Lighter USDC collateral")
        );
        // Original external order reserve (65 USDC) remains intact after failed modify
        assert_eq!(ledger.market_required(4206), dec!(65));

        let cmd_ok = UUID4::new();
        ledger
            .reserve_modify(CollateralModifyReservation {
                client_order_id: cloid,
                venue_order_id: Some(voi),
                command_id: cmd_ok,
                instrument_id: instrument_id(4206),
                market_id: 4206,
                side: OrderSide::Buy,
                current_leaves_qty: dec!(100),
                current_price: dec!(0.65),
                new_leaves_qty: dec!(100),
                new_price: dec!(0.70),
                full_payout: dec!(1),
            })
            .unwrap();

        // Promoted once (70 USDC), not double-counted (65 + 70 = 135)
        assert_eq!(ledger.market_required(4206), dec!(70));
    }

    #[rstest]
    fn clear_pending_modify_and_partial_fill_update_preserve_exact_reserve() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("80.00"));
        let cloid = ClientOrderId::from("O-PARTIAL");

        ledger
            .reserve_create(create_reservation(
                "O-PARTIAL",
                4206,
                OrderSide::Buy,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();

        let cmd_id = UUID4::new();
        ledger
            .reserve_modify(modify_reservation(
                cloid,
                cmd_id,
                4206,
                OrderSide::Buy,
                (dec!(100), dec!(0.65)),
                (dec!(100), dec!(0.75)),
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(75));

        // Partial fill shrinks base remaining qty to 40 while pending modify (75) stays active
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::Local(cloid),
            venue_order_id: Some(VenueOrderId::from("9901")),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(40),
            price: dec!(0.65),
            full_payout: dec!(1),
            order_version: None,
            updated_at_ns: 0,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(4206), dec!(75));

        // Clearing pending modify (e.g. after Updated event) drops reserve to remaining 40 * 0.65 = 26
        ledger.clear_pending_modify(&cloid);
        assert_eq!(ledger.market_required(4206), dec!(26));
    }

    #[rstest]
    fn balance_drop_denies_competing_create_and_modify_even_when_total_does_not_increase() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("65.00"));

        // Resting Buy 100 @ 0.65 reserves 65 USDC; smaller Sell 20 @ 0.65 (7 USDC) nets inside 65
        ledger
            .reserve_create(create_reservation(
                "O-BUY-65",
                4206,
                OrderSide::Buy,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        let sell_cloid = ClientOrderId::from("O-SELL-7");
        ledger
            .reserve_create(create_reservation(
                "O-SELL-7",
                4206,
                OrderSide::Sell,
                dec!(20),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();

        // Free USDC drops to 20 (e.g., perp activity) while 65 USDC resting Buy remains
        ledger.update_account_state(&account_state_usdc("20.00"));

        // Competing Sell 100 @ 0.65 (35 USDC) leaves total at 65, but 65 > 20 must be denied
        let create_err = ledger
            .reserve_create(create_reservation(
                "O-SELL-UNFUNDED",
                4206,
                OrderSide::Sell,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap_err();
        assert!(
            create_err
                .to_string()
                .contains("insufficient Lighter USDC collateral")
        );

        // Modifying the smaller Sell upward to 100 @ 0.65 also leaves total at 65 > 20 and must fail
        let mod_err = ledger
            .reserve_modify(modify_reservation(
                sell_cloid,
                UUID4::new(),
                4206,
                OrderSide::Sell,
                (dec!(20), dec!(0.65)),
                (dec!(100), dec!(0.65)),
            ))
            .unwrap_err();
        assert!(
            mod_err
                .to_string()
                .contains("insufficient Lighter USDC collateral")
        );
    }

    #[rstest]
    fn in_flight_opposite_side_ioc_adds_prefill_funding_to_current_resting_reserve() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("60.00"));

        // Resting Buy 100 @ 0.60 reserves 60 USDC
        ledger
            .reserve_create(create_reservation(
                "O-REST-BUY-60",
                4206,
                OrderSide::Buy,
                dec!(100),
                dec!(0.60),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(60));

        // IOC Sell 100 @ 0.65 needs 35 USDC before NO shares exist -> 60 + 35 = 95 > 60
        let err = ledger
            .reserve_create(create_reservation(
                "O-IOC-SELL-35",
                4206,
                OrderSide::Sell,
                dec!(100),
                dec!(0.65),
                dec!(1),
                false,
            ))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("insufficient Lighter USDC collateral")
        );

        // With 95 USDC free, the same IOC Sell is admitted and raises required reserve to 95
        ledger.update_account_state(&account_state_usdc("95.00"));
        ledger
            .reserve_create(create_reservation(
                "O-IOC-SELL-35",
                4206,
                OrderSide::Sell,
                dec!(100),
                dec!(0.65),
                dec!(1),
                false,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(95));
    }

    #[rstest]
    fn reset_for_reconnect_gates_signing_until_all_account_snapshots_arrive() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("100.00"));
        ledger.apply_positions(&[bo_pos(4206, 1, dec!(100))], true);

        ledger.reset_for_reconnect();

        // Even after a partial snapshot set, signing stays blocked
        ledger.mark_stream_synced(AccountStream::Orders);
        ledger.mark_stream_synced(AccountStream::Positions);
        ledger.mark_stream_synced(AccountStream::Assets);
        ledger.update_account_state(&account_state_usdc("100.00"));

        let err = ledger
            .reserve_create(create_reservation(
                "O-PRE-READY",
                4206,
                OrderSide::Buy,
                dec!(10),
                dec!(0.50),
                dec!(1),
                true,
            ))
            .unwrap_err();
        assert!(err.to_string().contains("still syncing after reconnect"));

        // Once UserStats also arrives, signing succeeds with fresh state
        ledger.mark_stream_synced(AccountStream::UserStats);
        ledger
            .reserve_create(create_reservation(
                "O-POST-READY",
                4206,
                OrderSide::Buy,
                dec!(10),
                dec!(0.50),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(5));
    }

    #[rstest]
    fn external_order_ignores_stale_order_version_working_update() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("100.00"));
        let voi = VenueOrderId::from("ext-ver-1");

        // Version 2 reserves 70 USDC (100 @ 0.70) at timestamp 2_000s
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi),
            venue_order_id: Some(voi),
            market_id: 19_999,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.70),
            full_payout: dec!(1),
            order_version: Some(2),
            updated_at_ns: 2_000_000_000_000,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(19_999), dec!(70));

        // Same-version frame with an older timestamp (`1_000s < 2_000s`) must not overwrite version 2
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi),
            venue_order_id: Some(voi),
            market_id: 19_999,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.50),
            full_payout: dec!(1),
            order_version: Some(2),
            updated_at_ns: 1_000_000_000_000,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(19_999), dec!(70));

        // Delayed version 1 working frame at 0.50 must not overwrite version 2
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi),
            venue_order_id: Some(voi),
            market_id: 19_999,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.50),
            full_payout: dec!(1),
            order_version: Some(1),
            updated_at_ns: 0,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(19_999), dec!(70));

        // A stale version 1 local update referencing the same venue order ID must also preserve
        // the newer external reserve rather than deleting it before checking freshness
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::Local(ClientOrderId::from("O-STALE-LOCAL")),
            venue_order_id: Some(voi),
            market_id: 19_999,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.50),
            full_payout: dec!(1),
            order_version: Some(1),
            updated_at_ns: 0,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(19_999), dec!(70));
    }

    #[rstest]
    fn malformed_position_invalidation_clears_stale_offsets_and_denies_unfunded_sell() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("5.00"));
        ledger.apply_positions(&[bo_pos(4206, 1, dec!(100))], true);

        // After malformed incremental bo_positions invalidation, stale 100 YES offset is cleared so 105 > 5 fails
        ledger.invalidate_positions(false);
        let err = ledger
            .reserve_create(create_reservation(
                "O-UNFUNDED-AFTER-MALFORMED",
                4206,
                OrderSide::Sell,
                dec!(300),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("insufficient Lighter USDC collateral")
        );

        // Malformed snapshot invalidation blocks BO signing even after Positions stream syncs,
        // until a valid bo_positions payload arrives
        ledger.update_account_state(&account_state_usdc("200.00"));
        ledger.invalidate_positions(true);
        ledger.mark_stream_synced(AccountStream::Positions);
        let snapshot_err = ledger
            .reserve_create(create_reservation(
                "O-BLOCKED-BY-MALFORMED-SNAPSHOT",
                4206,
                OrderSide::Buy,
                dec!(10),
                dec!(0.50),
                dec!(1),
                true,
            ))
            .unwrap_err();
        assert!(
            snapshot_err
                .to_string()
                .contains("position snapshot was malformed")
        );

        ledger.apply_positions(&[], true);
        ledger
            .reserve_create(create_reservation(
                "O-ALLOWED-AFTER-VALID-SNAPSHOT",
                4206,
                OrderSide::Buy,
                dec!(10),
                dec!(0.50),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(5));
    }

    #[rstest]
    fn stale_updated_at_working_update_preserves_newer_reserve() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("100.00"));
        let voi = VenueOrderId::from("ext-ts-1");

        // Explicit `Some(0)` order_version is normalized as absent so timestamp comparison applies
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi),
            venue_order_id: Some(voi),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.80),
            full_payout: dec!(1),
            order_version: Some(0),
            updated_at_ns: 2_000_000_000_000,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(4206), dec!(80));

        // Older working report (`updated_at_ns = 1_000 < 2_000`, also with `Some(0)`) must not reduce 80 -> 50
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi),
            venue_order_id: Some(voi),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.50),
            full_payout: dec!(1),
            order_version: Some(0),
            updated_at_ns: 1_000_000_000_000,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(4206), dec!(80));

        // Newer downward amendment (`updated_at_ns = 3_000 > 2_000`) updates normally
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi),
            venue_order_id: Some(voi),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.50),
            full_payout: dec!(1),
            order_version: Some(0),
            updated_at_ns: 3_000_000_000_000,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(4206), dec!(50));
    }

    #[rstest]
    fn cached_unowned_order_modify_keeps_single_identity_across_unowned_ws_updates_and_terminal() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("100.00"));
        let voi = VenueOrderId::from("ext-unowned-mod-1");
        let cloid = ClientOrderId::from("O-CACHED-UNOWNED");

        // Unowned external order discovered via WS (100 @ 0.50 = 50 USDC)
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi),
            venue_order_id: Some(voi),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.50),
            full_payout: dec!(1),
            order_version: None,
            updated_at_ns: 1_000_000_000_000,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(4206), dec!(50));

        // Versionless modify promotes to Local(cloid) with pending 100 @ 0.70 = 70 USDC
        let cmd_id = UUID4::new();
        ledger
            .reserve_modify(CollateralModifyReservation {
                client_order_id: cloid,
                venue_order_id: Some(voi),
                command_id: cmd_id,
                instrument_id: instrument_id(4206),
                market_id: 4206,
                side: OrderSide::Buy,
                current_leaves_qty: dec!(100),
                current_price: dec!(0.50),
                new_leaves_qty: dec!(100),
                new_price: dec!(0.70),
                full_payout: dec!(1),
            })
            .unwrap();

        assert_eq!(ledger.market_required(4206), dec!(70));

        // Subsequent unowned WS working report arrives keyed by External(voi): must NOT double-count
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi),
            venue_order_id: Some(voi),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.50),
            full_payout: dec!(1),
            order_version: None,
            updated_at_ns: 1_001_000_000_000,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(4206), dec!(70));

        // Modify rejection rollback returns reserve to 50 USDC while preserving voi mapping
        ledger.rollback_modify(&cloid, cmd_id);
        assert_eq!(ledger.market_required(4206), dec!(50));

        // Subsequent unowned WS terminal cancel keyed by External(voi) releases the entire reserve
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi),
            venue_order_id: Some(voi),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(0),
            price: dec!(0.50),
            full_payout: dec!(1),
            order_version: None,
            updated_at_ns: 1_002_000_000_000,
            is_resting: true,
            is_open: false,
        });

        assert_eq!(ledger.market_required(4206), dec!(0));
        assert_eq!(ledger.total_required(), dec!(0));
    }

    #[rstest]
    fn test_position_entry_quote_preserved_across_updates_and_cleared_on_close() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("100"));

        ledger.apply_positions(
            &[LighterBinaryOptionPosition {
                market_id: 4206,
                sign: -1,
                size: dec!(100),
                entry_quote: dec!(35),
                avg_entry_price: dec!(0.35),
            }],
            true,
        );

        assert_eq!(ledger.position_entry_quote(4206), Some(dec!(35)));

        // Partial reduction updates preserved entry quote.
        ledger.apply_positions(
            &[LighterBinaryOptionPosition {
                market_id: 4206,
                sign: -1,
                size: dec!(40),
                entry_quote: dec!(14),
                avg_entry_price: dec!(0.35),
            }],
            false,
        );

        assert_eq!(ledger.position_entry_quote(4206), Some(dec!(14)));

        // Reversal to long YES replaces entry quote.
        ledger.apply_positions(
            &[LighterBinaryOptionPosition {
                market_id: 4206,
                sign: 1,
                size: dec!(20),
                entry_quote: dec!(13),
                avg_entry_price: dec!(0.65),
            }],
            false,
        );

        assert_eq!(ledger.position_entry_quote(4206), Some(dec!(13)));

        // Explicit zero clears entry quote.
        ledger.apply_positions(
            &[LighterBinaryOptionPosition {
                market_id: 4206,
                sign: 1,
                size: dec!(0),
                entry_quote: dec!(0),
                avg_entry_price: dec!(0),
            }],
            false,
        );

        assert_eq!(ledger.position_entry_quote(4206), None);
    }

    #[rstest]
    fn test_reconcile_open_orders_snapshot_prunes_confirmed_resting_and_preserves_delayed_taker() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("200"));

        // 1. Confirmed local resting order (expired while disconnected) -> should be pruned.
        let expired_cloid = ClientOrderId::from("BO-RESTING-EXPIRED");
        let expired_voi = VenueOrderId::from("9001");
        ledger
            .reserve_create(CollateralCreateReservation {
                client_order_id: expired_cloid,
                instrument_id: instrument_id(4206),
                market_id: 4206,
                side: OrderSide::Buy,
                quantity: dec!(100),
                price: dec!(0.60),
                full_payout: dec!(1),
                is_resting: true,
            })
            .unwrap();

        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::Local(expired_cloid),
            venue_order_id: Some(expired_voi),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.60),
            full_payout: dec!(1),
            order_version: Some(1),
            updated_at_ns: 1_000,
            is_resting: true,
            is_open: true,
        });

        // 2. Confirmed local resting order still open in snapshot -> should be retained.
        let open_cloid = ClientOrderId::from("BO-RESTING-OPEN");
        let open_voi = VenueOrderId::from("9002");
        ledger
            .reserve_create(CollateralCreateReservation {
                client_order_id: open_cloid,
                instrument_id: instrument_id(4207),
                market_id: 4207,
                side: OrderSide::Buy,
                quantity: dec!(50),
                price: dec!(0.40),
                full_payout: dec!(1),
                is_resting: true,
            })
            .unwrap();

        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::Local(open_cloid),
            venue_order_id: Some(open_voi),
            market_id: 4207,
            side: OrderSide::Buy,
            remaining_qty: dec!(50),
            price: dec!(0.40),
            full_payout: dec!(1),
            order_version: Some(1),
            updated_at_ns: 1_000,
            is_resting: true,
            is_open: true,
        });

        // 3. In-flight delayed taker (Immediate) reservation -> must NOT be pruned.
        let taker_cloid = ClientOrderId::from("BO-TAKER-DELAYED");
        ledger
            .reserve_create(CollateralCreateReservation {
                client_order_id: taker_cloid,
                instrument_id: instrument_id(4208),
                market_id: 4208,
                side: OrderSide::Buy,
                quantity: dec!(50),
                price: dec!(0.50),
                full_payout: dec!(1),
                is_resting: false,
            })
            .unwrap();

        // 4. Unconfirmed in-flight local resting create (venue_order_id = None) -> must NOT be pruned.
        let unconfirmed_cloid = ClientOrderId::from("BO-RESTING-UNCONFIRMED");
        ledger
            .reserve_create(CollateralCreateReservation {
                client_order_id: unconfirmed_cloid,
                instrument_id: instrument_id(4209),
                market_id: 4209,
                side: OrderSide::Buy,
                quantity: dec!(20),
                price: dec!(0.50),
                full_payout: dec!(1),
                is_resting: true,
            })
            .unwrap();

        assert_eq!(ledger.total_required(), dec!(115));

        let present_keys = AHashSet::new();
        let present_venue_ids = AHashSet::from([open_voi]);
        ledger.reconcile_open_orders_snapshot(&present_keys, &present_venue_ids);

        // Expired confirmed resting order (60 USDC) pruned; open (20) + taker (25) + unconfirmed (10) = 55 remain.
        assert_eq!(ledger.market_required(4206), dec!(0));
        assert_eq!(ledger.market_required(4207), dec!(20));
        assert_eq!(ledger.market_required(4208), dec!(25));
        assert_eq!(ledger.market_required(4209), dec!(10));
        assert_eq!(ledger.total_required(), dec!(55));

        // A subsequent valid open WS update for an order omitted from an earlier reconnect snapshot
        // can still restore its reserve rather than being permanently banned.
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::Local(expired_cloid),
            venue_order_id: Some(expired_voi),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.60),
            full_payout: dec!(1),
            order_version: Some(1),
            updated_at_ns: 1_500,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.market_required(4206), dec!(60));
        assert_eq!(ledger.total_required(), dec!(115));
    }

    #[rstest]
    fn test_apply_positions_with_skipped_preserves_skipped_holding_and_entry_quote() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.apply_positions(
            &[
                LighterBinaryOptionPosition {
                    market_id: 4206,
                    sign: 1,
                    size: dec!(100),
                    entry_quote: dec!(65),
                    avg_entry_price: dec!(0.65),
                },
                LighterBinaryOptionPosition {
                    market_id: 4207,
                    sign: -1,
                    size: dec!(50),
                    entry_quote: dec!(20),
                    avg_entry_price: dec!(0.40),
                },
            ],
            true,
        );

        // Snapshot skips market 4206 (e.g., unparsable row) while clearing 4207.
        ledger.apply_positions_with_skipped(&[], true, &[4206]);

        assert_eq!(ledger.position_entry_quote(4206), Some(dec!(65)));
        assert_eq!(ledger.position_entry_quote(4207), None);
    }

    #[rstest]
    fn test_stale_open_order_update_after_terminal_does_not_restore_reserve() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("100.000000"));

        let cloid = ClientOrderId::from("BO-STALE-OPEN");
        let voi = VenueOrderId::from("9101");
        ledger
            .reserve_create(CollateralCreateReservation {
                client_order_id: cloid,
                instrument_id: instrument_id(4206),
                market_id: 4206,
                side: OrderSide::Buy,
                quantity: dec!(50),
                price: dec!(0.60),
                full_payout: dec!(1),
                is_resting: true,
            })
            .unwrap();

        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::Local(cloid),
            venue_order_id: Some(voi),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: Decimal::ZERO,
            price: dec!(0.60),
            full_payout: dec!(1),
            order_version: Some(2),
            updated_at_ns: 2_000,
            is_resting: true,
            is_open: false,
        });

        assert_eq!(ledger.total_required(), Decimal::ZERO);

        // Stale REST open row arriving after WS cancellation must not recreate the reserve.
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::Local(cloid),
            venue_order_id: Some(voi),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(50),
            price: dec!(0.60),
            full_payout: dec!(1),
            order_version: Some(1),
            updated_at_ns: 1_000,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.total_required(), Decimal::ZERO);
    }

    #[rstest]
    fn rollback_modify_ignores_mismatched_command_id() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("100.00"));
        let cloid = ClientOrderId::from("O-MOD-STALE-CMD");

        ledger
            .reserve_create(create_reservation(
                "O-MOD-STALE-CMD",
                4206,
                OrderSide::Buy,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();

        let active_cmd = UUID4::new();
        ledger
            .reserve_modify(modify_reservation(
                cloid,
                active_cmd,
                4206,
                OrderSide::Buy,
                (dec!(100), dec!(0.65)),
                (dec!(100), dec!(0.75)),
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(75));

        ledger.rollback_modify(&cloid, UUID4::new());
        assert_eq!(ledger.market_required(4206), dec!(75));

        ledger.rollback_modify(&cloid, active_cmd);
        assert_eq!(ledger.market_required(4206), dec!(65));
    }

    #[rstest]
    fn failed_reserve_create_overwrite_restores_previous_order_and_market() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("70.00"));

        ledger
            .reserve_create(create_reservation(
                "O-DUP",
                4206,
                OrderSide::Buy,
                dec!(100),
                dec!(0.65),
                dec!(1),
                true,
            ))
            .unwrap();
        assert_eq!(ledger.market_required(4206), dec!(65));

        let err = ledger
            .reserve_create(create_reservation(
                "O-DUP",
                4207,
                OrderSide::Buy,
                dec!(100),
                dec!(0.80),
                dec!(1),
                true,
            ))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("insufficient Lighter USDC collateral")
        );
        assert_eq!(ledger.market_required(4206), dec!(65));
        assert_eq!(ledger.market_required(4207), Decimal::ZERO);
        assert_eq!(ledger.total_required(), dec!(65));
    }

    #[rstest]
    fn release_external_order_releases_unpromoted_and_promoted_orders() {
        let ledger = BinaryOptionCollateralLedger::new();
        ledger.update_account_state(&account_state_usdc("200.00"));

        let voi1 = VenueOrderId::from("7001");
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi1),
            venue_order_id: Some(voi1),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.65),
            full_payout: dec!(1),
            order_version: Some(1),
            updated_at_ns: 1_000,
            is_resting: true,
            is_open: true,
        });

        assert_eq!(ledger.total_required(), dec!(65));

        ledger.release_external_order(&voi1);
        assert_eq!(ledger.total_required(), Decimal::ZERO);

        let voi2 = VenueOrderId::from("7002");
        let cloid = ClientOrderId::from("O-PROMOTED");
        ledger.apply_order_update(CollateralOrderUpdate {
            key: CollateralOrderKey::External(voi2),
            venue_order_id: Some(voi2),
            market_id: 4206,
            side: OrderSide::Buy,
            remaining_qty: dec!(100),
            price: dec!(0.65),
            full_payout: dec!(1),
            order_version: Some(1),
            updated_at_ns: 2_000,
            is_resting: true,
            is_open: true,
        });

        let mut modify = modify_reservation(
            cloid,
            UUID4::new(),
            4206,
            OrderSide::Buy,
            (dec!(100), dec!(0.65)),
            (dec!(100), dec!(0.70)),
        );
        modify.venue_order_id = Some(voi2);
        ledger.reserve_modify(modify).unwrap();
        assert_eq!(ledger.total_required(), dec!(70));

        ledger.release_external_order(&voi2);
        assert_eq!(ledger.total_required(), Decimal::ZERO);
    }
}
