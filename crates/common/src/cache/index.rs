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

use ahash::{AHashMap, AHashSet};
use nautilus_model::{
    enums::OmsType,
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, PositionId, StrategyId,
        Venue, VenueOrderId,
    },
    position::Position,
    types::{Currency, fixed::FIXED_PRECISION, money::MONEY_RAW_MAX},
};
use rust_decimal::Decimal;

/// A key-value lookup index for a `Cache`.
#[derive(Debug)]
pub(super) struct CacheIndex {
    pub(crate) venue_accounts: AHashMap<Venue, AHashSet<AccountId>>,
    pub(crate) venue_orders: AHashMap<Venue, AHashSet<ClientOrderId>>,
    pub(crate) venue_positions: AHashMap<Venue, AHashSet<PositionId>>,
    pub(crate) venue_order_ids: AHashMap<VenueOrderId, ClientOrderId>,
    pub(crate) client_order_ids: AHashMap<ClientOrderId, VenueOrderId>,
    pub(crate) order_position: AHashMap<ClientOrderId, PositionId>,
    pub(crate) order_strategy: AHashMap<ClientOrderId, StrategyId>,
    pub(crate) order_client: AHashMap<ClientOrderId, ClientId>,
    pub(crate) position_strategy: AHashMap<PositionId, StrategyId>,
    pub(crate) position_oms: AHashMap<PositionId, OmsType>,
    pub(crate) position_orders: AHashMap<PositionId, AHashSet<ClientOrderId>>,
    pub(crate) position_pnl_bounds: AHashMap<InstrumentId, Option<PositionPnlBound>>,
    pub(crate) instrument_orders: AHashMap<InstrumentId, AHashSet<ClientOrderId>>,
    pub(crate) instrument_positions: AHashMap<InstrumentId, AHashSet<PositionId>>,
    pub(crate) strategy_orders: AHashMap<StrategyId, AHashSet<ClientOrderId>>,
    pub(crate) strategy_positions: AHashMap<StrategyId, AHashSet<PositionId>>,
    pub(crate) account_orders: AHashMap<AccountId, AHashSet<ClientOrderId>>,
    pub(crate) account_positions: AHashMap<AccountId, AHashSet<PositionId>>,
    pub(crate) exec_algorithm_orders: AHashMap<ExecAlgorithmId, AHashSet<ClientOrderId>>,
    pub(crate) exec_spawn_orders: AHashMap<ClientOrderId, AHashSet<ClientOrderId>>,
    pub(crate) orders: AHashSet<ClientOrderId>,
    pub(crate) orders_active_local: AHashSet<ClientOrderId>,
    pub(crate) orders_open: AHashSet<ClientOrderId>,
    pub(crate) orders_closed: AHashSet<ClientOrderId>,
    pub(crate) orders_emulated: AHashSet<ClientOrderId>,
    pub(crate) orders_inflight: AHashSet<ClientOrderId>,
    pub(crate) orders_pending_cancel: AHashSet<ClientOrderId>,
    pub(crate) positions: AHashSet<PositionId>,
    pub(crate) positions_open: AHashSet<PositionId>,
    pub(crate) positions_closed: AHashSet<PositionId>,
    pub(crate) strategies: AHashSet<StrategyId>,
    pub(crate) exec_algorithms: AHashSet<ExecAlgorithmId>,
}

impl Default for CacheIndex {
    /// Creates a new default [`CacheIndex`] instance.
    fn default() -> Self {
        Self {
            venue_accounts: AHashMap::new(),
            venue_orders: AHashMap::new(),
            venue_positions: AHashMap::new(),
            venue_order_ids: AHashMap::new(),
            client_order_ids: AHashMap::new(),
            order_position: AHashMap::new(),
            order_strategy: AHashMap::new(),
            order_client: AHashMap::new(),
            position_strategy: AHashMap::new(),
            position_oms: AHashMap::new(),
            position_orders: AHashMap::new(),
            position_pnl_bounds: AHashMap::new(),
            instrument_orders: AHashMap::new(),
            instrument_positions: AHashMap::new(),
            strategy_orders: AHashMap::new(),
            strategy_positions: AHashMap::new(),
            account_orders: AHashMap::new(),
            account_positions: AHashMap::new(),
            exec_algorithm_orders: AHashMap::new(),
            exec_spawn_orders: AHashMap::new(),
            orders: AHashSet::new(),
            orders_active_local: AHashSet::new(),
            orders_open: AHashSet::new(),
            orders_closed: AHashSet::new(),
            orders_emulated: AHashSet::new(),
            orders_inflight: AHashSet::new(),
            orders_pending_cancel: AHashSet::new(),
            positions: AHashSet::new(),
            positions_open: AHashSet::new(),
            positions_closed: AHashSet::new(),
            strategies: AHashSet::new(),
            exec_algorithms: AHashSet::new(),
        }
    }
}

impl CacheIndex {
    /// Clears the index which will clear/reset all internal state.
    pub(super) fn clear(&mut self) {
        self.clear_entities();
        self.venue_order_ids.clear();
        self.client_order_ids.clear();
        self.order_position.clear();
        self.order_client.clear();
        self.position_oms.clear();
        self.orders_pending_cancel.clear();
    }

    pub(super) fn clear_entities(&mut self) {
        self.venue_accounts.clear();
        self.venue_orders.clear();
        self.venue_positions.clear();
        self.order_strategy.clear();
        self.position_strategy.clear();
        self.position_orders.clear();
        self.position_pnl_bounds.clear();
        self.instrument_orders.clear();
        self.instrument_positions.clear();
        self.strategy_orders.clear();
        self.strategy_positions.clear();
        self.account_orders.clear();
        self.account_positions.clear();
        self.exec_algorithm_orders.clear();
        self.exec_spawn_orders.clear();
        self.orders.clear();
        self.orders_active_local.clear();
        self.orders_open.clear();
        self.orders_closed.clear();
        self.orders_emulated.clear();
        self.orders_inflight.clear();
        self.positions.clear();
        self.positions_open.clear();
        self.positions_closed.clear();
        self.strategies.clear();
        self.exec_algorithms.clear();
    }

    pub(super) fn add_venue_account(&mut self, account_id: AccountId) {
        let venue = account_id.get_issuer();
        let account_ids = self.venue_accounts.entry(venue).or_default();

        if account_ids.insert(account_id) && account_ids.len() > 1 {
            log::warn!(
                "Account {account_id} shares issuer {venue} with another account; venue-only account lookups for {venue} no longer resolve"
            );
        }
    }
}

#[derive(Debug)]
pub(super) struct PositionPnlBound {
    currency: Currency,
    max_abs_raw: u128,
}

impl PositionPnlBound {
    pub(super) fn new(currency: Currency) -> Self {
        Self {
            currency,
            max_abs_raw: 0,
        }
    }

    pub(super) fn include(&mut self, position: &Position) -> bool {
        if !self.matches_currency(position.settlement_currency) {
            return false;
        }

        let Some(scale) = FIXED_PRECISION.checked_sub(self.currency.precision) else {
            return false;
        };

        let Some(pnl) = position.realized_pnl else {
            return true;
        };

        if !self.matches_currency(pnl.currency) {
            return false;
        }

        #[allow(
            clippy::useless_conversion,
            reason = "Money raw width depends on precision mode"
        )]
        let abs_raw = u128::from(pnl.raw().unsigned_abs());

        // Unit-rate conversion rounds each position before summing
        let unit = 10_u128.pow(u32::from(scale));
        let rounded_bound = abs_raw.div_ceil(unit).saturating_mul(unit);
        self.max_abs_raw = self.max_abs_raw.max(rounded_bound);
        true
    }

    pub(super) fn covers(&self, currency: Option<Currency>, position_count: usize) -> bool {
        if position_count == 0 || currency.is_some_and(|currency| !self.matches_currency(currency))
        {
            return false;
        }

        // Bound every intermediate sum, regardless of position order
        let max = (MONEY_RAW_MAX as u128).min(Decimal::MAX.mantissa().unsigned_abs());
        self.max_abs_raw.saturating_mul(position_count as u128) <= max
    }

    fn matches_currency(&self, currency: Currency) -> bool {
        self.currency == currency && self.currency.precision == currency.precision
    }
}
