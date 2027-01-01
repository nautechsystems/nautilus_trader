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

//! Provides a generic `Portfolio` for all environments.

use std::{
    cell::{OnceCell, RefCell},
    collections::{BTreeSet, VecDeque},
    convert::Infallible,
    fmt::Debug,
    rc::Rc,
};

use ahash::{AHashMap, AHashSet};
use indexmap::{IndexMap, IndexSet};
use nautilus_analysis::{
    analyzer::{PortfolioAnalyzer, Statistic},
    snapshot::PortfolioStatistics,
};
use nautilus_common::{
    cache::{AccountLookupError, AccountRef, Cache, OrderRef},
    clock::Clock,
    enums::LogColor,
    msgbus::{self, MessagingSwitchboard, TypedHandler, TypedIntoHandler},
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos, WeakCell, correctness::CorrectnessResult};
use nautilus_model::{
    accounts::{Account, AccountAny},
    data::{Bar, MarkPriceUpdate, QuoteTick},
    enums::{
        CurrencyType, InstrumentClass, OptionPremiumStyle, OrderType, PositionSide, PriceType,
    },
    events::{
        AccountState, OrderEventAny, PortfolioSnapshot,
        account::state::{
            BALANCES_ACCRUED_INFO_KEY, BALANCES_ARE_CASH_INFO_KEY, BALANCES_ARE_EQUITY_INFO_KEY,
        },
        position::PositionEvent,
    },
    identifiers::{AccountId, ClientOrderId, InstrumentId, PositionId, Venue},
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    position::{Position, PositionReplayEvent},
    types::{
        AccountBalance, Currency, MarginBalance, Money, Price,
        fixed::{FIXED_PRECISION, mantissa_exponent_to_fixed_i128, raw_scales_match},
        money::MoneyRaw,
    },
};
use rust_decimal::Decimal;

use crate::{config::PortfolioConfig, manager::AccountsManager};

// Sized for post-run backtest analysis (e.g. ~11 days at 1s cadence, or years
// at per-minute cadence), long-lived live deployments should consume snapshots
// via the message bus instead of relying on this buffer.
const SNAPSHOT_BUFFER_CAP: usize = 1_000_000;
const EQUITY_CURVE_TIMER_PREFIX: &str = "portfolio_equity_curve.";
const SNAPSHOT_TIMER_PREFIX: &str = "portfolio_snapshot.";

// Unpriced instruments under each venue, per queried account
type MissingPrices = AHashMap<Venue, AHashMap<Option<AccountId>, AHashSet<InstrumentId>>>;

struct PortfolioState {
    accounts: AccountsManager,
    analyzer: PortfolioAnalyzer,
    unrealized_pnls: IndexMap<InstrumentId, Money>,
    recorded_closes: IndexMap<ClosedPositionCycle, RecordedClose>,
    processed_fill_voids: AHashMap<PositionId, UUID4>,
    invalidated_trade_snapshots: AHashSet<PositionId>,
    snapshot_sum_per_position: AHashMap<PositionId, Money>,
    snapshot_last_per_position: AHashMap<PositionId, LastSnapshotFrame>,
    snapshot_currency_mismatches: AHashSet<PositionId>,
    snapshot_aggregation_overflows: AHashSet<PositionId>,
    snapshot_processed_counts: AHashMap<PositionId, usize>,
    snapshot_processed_revisions: AHashMap<PositionId, u64>,
    snapshot_account_ids: AHashMap<PositionId, AccountId>,
    net_positions: IndexMap<InstrumentId, Decimal>,
    pending_calcs: AHashSet<InstrumentId>,
    bar_close_prices: AHashMap<InstrumentId, Price>,
    last_prices: AHashMap<(InstrumentId, PositionSide), Price>,
    last_xrates: AHashMap<(Venue, Currency, Currency), Decimal>,
    stale_prices: AHashSet<(InstrumentId, PositionSide)>,
    stale_xrates: AHashSet<(Venue, Currency, Currency)>,
    initialized: bool,
    last_account_state_log_ts: AHashMap<AccountId, UnixNanos>,
    last_published_account_states: AHashMap<AccountId, UUID4>,
    min_account_state_logging_interval_ns: DurationNanos,
    venues_missing_price: MissingPrices,
    // Holdings of other venues which `equity` could not price under a venue. It alone values them,
    // so other queries on that venue must not drop them
    venues_missing_price_elsewhere: MissingPrices,
    account_open_positions: AHashMap<AccountId, usize>,
    equity_curve_accounts: AHashSet<AccountId>,
    equity_curve_finalized: bool,
    portfolio_snapshots: AHashMap<AccountId, VecDeque<PortfolioSnapshot>>,
    pre_position_fill_events: AHashSet<UUID4>,
    balance_error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ClosedPositionCycle {
    position_id: PositionId,
    ts_opened: UnixNanos,
    last_fill_id: Option<UUID4>,
    opening_order_id: Option<ClientOrderId>,
}

impl ClosedPositionCycle {
    fn new(position_id: PositionId, position: &Position) -> Self {
        let last_fill_id = position
            .events
            .last()
            .map(|fill| fill.event_id)
            .or_else(|| position.fee_only_fill_id());

        Self {
            position_id,
            ts_opened: position.ts_opened,
            last_fill_id,
            opening_order_id: last_fill_id.is_none().then_some(position.opening_order_id),
        }
    }
}

struct RecordedClose {
    pnl: Money,
    pnl_converted: Option<Money>,
    ts_event: UnixNanos,
    fee_only_account: Option<AccountId>,
}

impl RecordedClose {
    fn matches(&self, position: &Position) -> bool {
        position.realized_pnl == Some(self.pnl) && position.ts_last == self.ts_event
    }
}

struct LastSnapshotFrame {
    realized_pnl: Money,
    fill_ids: AHashSet<UUID4>,
}

impl LastSnapshotFrame {
    fn new(snapshot: &Position, realized_pnl: Money) -> Self {
        Self {
            realized_pnl,
            fill_ids: snapshot.events.iter().map(|fill| fill.event_id).collect(),
        }
    }

    fn duplicates_closed_cycle(&self, position: &Position) -> bool {
        if position.is_open() || position.realized_pnl != Some(self.realized_pnl) {
            return false;
        }

        if position.events.is_empty() {
            // Replay retains the cycle's fill IDs after every effective fill has been voided
            self.fill_ids.is_empty()
                || position.replay_events.iter().any(|event| {
                    matches!(event, PositionReplayEvent::Filled(fill) if self.fill_ids.contains(&fill.event_id))
                })
        } else {
            position
                .events
                .iter()
                .any(|fill| self.fill_ids.contains(&fill.event_id))
        }
    }
}

#[derive(Clone, Copy)]
enum OrderUpdateSource {
    Endpoint,
    Topic,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkValueMode {
    Gross,
    Equity,
    Margin,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnrealizedPnlError {
    MissingInput,
    Invalid,
}

impl PortfolioState {
    fn new(
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
        config: &PortfolioConfig,
    ) -> Self {
        let min_account_state_logging_interval_ns = config
            .min_account_state_logging_interval_ms
            .map_or_default(DurationNanos::from_millis);

        Self {
            accounts: AccountsManager::new(clock, cache),
            analyzer: PortfolioAnalyzer::default(),
            unrealized_pnls: IndexMap::new(),
            recorded_closes: IndexMap::new(),
            processed_fill_voids: AHashMap::new(),
            invalidated_trade_snapshots: AHashSet::new(),
            snapshot_sum_per_position: AHashMap::new(),
            snapshot_last_per_position: AHashMap::new(),
            snapshot_currency_mismatches: AHashSet::new(),
            snapshot_aggregation_overflows: AHashSet::new(),
            snapshot_processed_counts: AHashMap::new(),
            snapshot_processed_revisions: AHashMap::new(),
            snapshot_account_ids: AHashMap::new(),
            net_positions: IndexMap::new(),
            pending_calcs: AHashSet::new(),
            bar_close_prices: AHashMap::new(),
            last_prices: AHashMap::new(),
            last_xrates: AHashMap::new(),
            stale_prices: AHashSet::new(),
            stale_xrates: AHashSet::new(),
            initialized: false,
            last_account_state_log_ts: AHashMap::new(),
            last_published_account_states: AHashMap::new(),
            min_account_state_logging_interval_ns,
            venues_missing_price: AHashMap::new(),
            venues_missing_price_elsewhere: AHashMap::new(),
            account_open_positions: AHashMap::new(),
            equity_curve_accounts: AHashSet::new(),
            equity_curve_finalized: false,
            portfolio_snapshots: AHashMap::new(),
            pre_position_fill_events: AHashSet::new(),
            balance_error: None,
        }
    }

    fn reset(&mut self) {
        log::debug!("RESETTING");
        self.net_positions.clear();
        self.unrealized_pnls.clear();
        self.recorded_closes.clear();
        self.processed_fill_voids.clear();
        self.invalidated_trade_snapshots.clear();
        self.snapshot_sum_per_position.clear();
        self.snapshot_last_per_position.clear();
        self.snapshot_currency_mismatches.clear();
        self.snapshot_aggregation_overflows.clear();
        self.snapshot_processed_counts.clear();
        self.snapshot_processed_revisions.clear();
        self.snapshot_account_ids.clear();
        self.pending_calcs.clear();
        self.bar_close_prices.clear();
        self.last_prices.clear();
        self.last_xrates.clear();
        self.stale_prices.clear();
        self.stale_xrates.clear();
        self.last_account_state_log_ts.clear();
        self.last_published_account_states.clear();
        self.venues_missing_price.clear();
        self.venues_missing_price_elsewhere.clear();
        self.account_open_positions.clear();
        self.equity_curve_accounts.clear();
        self.equity_curve_finalized = false;
        self.portfolio_snapshots.clear();
        self.pre_position_fill_events.clear();
        self.balance_error = None;
        self.analyzer.reset();
        self.initialized = false;
        log::debug!("READY");
    }

    fn recorded_realized_pnls(&self) -> AHashMap<Currency, Vec<(PositionId, UnixNanos, f64)>> {
        let mut analyzer = PortfolioAnalyzer::new();
        for (cycle, close) in &self.recorded_closes {
            analyzer.record_trade(&cycle.position_id, close.ts_event, &close.pnl);
            if let Some(pnl) = &close.pnl_converted {
                analyzer.record_trade(&cycle.position_id, close.ts_event, pnl);
            }
        }

        for records in analyzer.recorded_realized_pnls.values_mut() {
            records.sort_by_key(|(_, ts_event, _)| *ts_event);
        }

        analyzer.recorded_realized_pnls
    }

    fn add_unrecorded_trade(
        &self,
        analyzer: &mut PortfolioAnalyzer,
        position: &Position,
        cycle: Option<ClosedPositionCycle>,
    ) {
        if let Some(pnl) = &position.realized_pnl
            && cycle.is_none_or(|cycle| !self.recorded_closes.contains_key(&cycle))
        {
            analyzer.add_trade(&position.id, position.ts_last, pnl);
        }
    }
}

pub struct Portfolio {
    pub(crate) clock: Rc<RefCell<dyn Clock>>,
    pub(crate) cache: Rc<RefCell<Cache>>,
    inner: Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
}

impl Debug for Portfolio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(Portfolio)).finish()
    }
}

impl Portfolio {
    pub fn new(
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
        config: Option<PortfolioConfig>,
    ) -> Self {
        let config = config.unwrap_or_default();
        let inner = Rc::new(RefCell::new(PortfolioState::new(
            Rc::clone(&clock),
            Rc::clone(&cache),
            &config,
        )));

        Self::register_message_handlers(&cache, &clock, &inner, config);

        Self {
            clock,
            cache,
            inner,
            config,
        }
    }

    /// Creates a shallow clone of the Portfolio that shares the same internal state.
    ///
    /// This is useful when multiple components need to reference the same Portfolio
    /// without creating duplicate msgbus handler registrations.
    #[must_use]
    pub fn clone_shallow(&self) -> Self {
        Self {
            clock: Rc::clone(&self.clock),
            cache: Rc::clone(&self.cache),
            inner: Rc::clone(&self.inner),
            config: self.config,
        }
    }

    fn register_message_handlers(
        cache: &Rc<RefCell<Cache>>,
        clock: &Rc<RefCell<dyn Clock>>,
        inner: &Rc<RefCell<PortfolioState>>,
        config: PortfolioConfig,
    ) {
        let inner_weak = WeakCell::from(Rc::downgrade(inner));

        // Typed handlers for subscriptions
        let update_account_handler = {
            let cache = Rc::clone(cache);
            let clock = Rc::clone(clock);
            let inner = WeakCell::clone(&inner_weak);

            TypedHandler::from(move |event: &AccountState| {
                if let Some(inner_rc) = inner.upgrade() {
                    let inner_rc: Rc<RefCell<PortfolioState>> = inner_rc.into();
                    update_account(&clock, &cache, &inner_rc, config, event);
                }
            })
        };

        let update_position_handler = {
            let cache = Rc::clone(cache);
            let clock = Rc::clone(clock);
            let inner = WeakCell::clone(&inner_weak);
            TypedHandler::from(move |event: &PositionEvent| {
                if let Some(inner_rc) = inner.upgrade() {
                    let inner_rc: Rc<RefCell<PortfolioState>> = inner_rc.into();
                    update_position(&cache, &clock, &inner_rc, config, event);
                }
            })
        };

        let update_quote_handler = {
            let cache = Rc::clone(cache);
            let clock = Rc::clone(clock);
            let inner = WeakCell::clone(&inner_weak);
            TypedHandler::from(move |quote: &QuoteTick| {
                if let Some(inner_rc) = inner.upgrade() {
                    let inner_rc: Rc<RefCell<PortfolioState>> = inner_rc.into();
                    update_quote_tick(&cache, &clock, &inner_rc, config, quote);
                }
            })
        };

        let update_bar_handler = {
            let cache = Rc::clone(cache);
            let clock = Rc::clone(clock);
            let inner = WeakCell::clone(&inner_weak);
            TypedHandler::from(move |bar: &Bar| {
                if let Some(inner_rc) = inner.upgrade() {
                    let inner_rc: Rc<RefCell<PortfolioState>> = inner_rc.into();
                    update_bar(&cache, &clock, &inner_rc, config, bar);
                }
            })
        };

        let update_mark_price_handler = {
            let cache = Rc::clone(cache);
            let clock = Rc::clone(clock);
            let inner = WeakCell::clone(&inner_weak);
            TypedHandler::from(move |mark_price: &MarkPriceUpdate| {
                if let Some(inner_rc) = inner.upgrade() {
                    let inner_rc: Rc<RefCell<PortfolioState>> = inner_rc.into();
                    update_instrument_id(
                        &cache,
                        &clock,
                        &inner_rc,
                        config,
                        &mark_price.instrument_id,
                    );
                }
            })
        };

        let update_order_handler = {
            let cache = Rc::clone(cache);
            let clock = Rc::clone(clock);
            let inner = WeakCell::clone(&inner_weak);
            TypedHandler::from(move |event: &OrderEventAny| {
                if let Some(inner_rc) = inner.upgrade() {
                    let inner_rc: Rc<RefCell<PortfolioState>> = inner_rc.into();
                    on_order_event(&cache, &clock, &inner_rc, config, event);
                }
            })
        };

        let endpoint = MessagingSwitchboard::portfolio_update_account();
        msgbus::register_account_state_endpoint(endpoint, update_account_handler);

        let update_order_endpoint_handler = {
            let cache = Rc::clone(cache);
            let clock = Rc::clone(clock);
            let inner = inner_weak;
            TypedIntoHandler::from(move |event: OrderEventAny| {
                if let Some(inner_rc) = inner.upgrade() {
                    let inner_rc: Rc<RefCell<PortfolioState>> = inner_rc.into();
                    update_order(
                        &cache,
                        &clock,
                        &inner_rc,
                        config,
                        &event,
                        OrderUpdateSource::Endpoint,
                    );
                }
            })
        };
        msgbus::register_order_event_endpoint(
            MessagingSwitchboard::portfolio_update_order(),
            update_order_endpoint_handler,
        );

        msgbus::subscribe_quotes("data.quotes.*".into(), update_quote_handler, Some(10));

        if config.bar_updates {
            msgbus::subscribe_bars("data.bars.*EXTERNAL".into(), update_bar_handler, Some(10));
        }

        if config.use_mark_prices {
            msgbus::subscribe_mark_prices(
                "data.mark_prices.*".into(),
                update_mark_price_handler,
                Some(10),
            );
        }
        msgbus::subscribe_order_events("events.order.*".into(), update_order_handler, Some(10));
        msgbus::subscribe_position_events(
            "events.position.*".into(),
            update_position_handler,
            Some(10),
        );
    }

    pub fn reset(&mut self) {
        log::debug!("RESETTING");
        let (snapshot_accounts, equity_curve_accounts) = {
            let inner = self.inner.borrow();
            (
                inner
                    .account_open_positions
                    .keys()
                    .copied()
                    .collect::<Vec<_>>(),
                inner
                    .equity_curve_accounts
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
            )
        };

        for account_id in snapshot_accounts {
            self.clock
                .borrow_mut()
                .cancel_timer(&snapshot_timer_name(account_id));
        }

        for account_id in equity_curve_accounts {
            self.clock
                .borrow_mut()
                .cancel_timer(&equity_curve_timer_name(account_id));
        }
        self.inner.borrow_mut().reset();
        log::debug!("READY");
    }

    /// Returns a reference to the cache.
    #[must_use]
    pub fn cache(&self) -> &Rc<RefCell<Cache>> {
        &self.cache
    }

    /// Returns a reference to the clock.
    #[must_use]
    pub fn clock(&self) -> &Rc<RefCell<dyn Clock>> {
        &self.clock
    }

    /// Returns `true` if the portfolio has been initialized.
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.inner.borrow().initialized
    }

    /// Returns the locked balances for the `account_id`, or for the account issued under `venue`
    /// when no account ID is given.
    ///
    /// Locked balances represent funds reserved for open orders. A venue-only query resolves only
    /// when exactly one account is issued under the venue; otherwise it returns an empty map.
    #[must_use]
    pub fn balances_locked(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<Currency, Money> {
        let cache = self.cache.borrow();
        resolve_account(&cache, Some(venue), account_id).map_or_else(
            || {
                log::error!(
                    "Cannot get balances locked: no account resolved for venue={venue}, account_id={account_id:?}"
                );
                IndexMap::new()
            },
            |account| account.balances_locked(),
        )
    }

    /// Returns the initial margin requirements for the `account_id`, or for the account issued
    /// under `venue` when no account ID is given.
    ///
    /// Only applicable for margin accounts. Returns empty map for cash accounts. A venue-only
    /// query resolves only when exactly one account is issued under the venue; otherwise it
    /// returns an empty map.
    #[must_use]
    pub fn instrument_initial_margins(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<InstrumentId, Money> {
        let cache = self.cache.borrow();
        resolve_account(&cache, Some(venue), account_id).map_or_else(
            || {
                log::error!(
                    "Cannot get initial (order) margins: no account resolved for venue={venue}, account_id={account_id:?}"
                );
                IndexMap::new()
            },
            |account| match &*account {
                AccountAny::Margin(margin_account) => margin_account.initial_margins(),
                AccountAny::Cash(_) | AccountAny::Betting(_) | AccountAny::Wallet(_) => {
                    log::warn!("Initial margins not applicable for unleveraged account");
                    IndexMap::new()
                }
            },
        )
    }

    /// Returns the maintenance margin requirements for the `account_id`, or for the account
    /// issued under `venue` when no account ID is given.
    ///
    /// Only applicable for margin accounts. Returns empty map for cash accounts. A venue-only
    /// query resolves only when exactly one account is issued under the venue; otherwise it
    /// returns an empty map.
    #[must_use]
    pub fn instrument_maintenance_margins(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<InstrumentId, Money> {
        let cache = self.cache.borrow();
        resolve_account(&cache, Some(venue), account_id).map_or_else(
            || {
                log::error!(
                    "Cannot get maintenance (position) margins: no account resolved for venue={venue}, account_id={account_id:?}"
                );
                IndexMap::new()
            },
            |account| match &*account {
                AccountAny::Margin(margin_account) => margin_account.maintenance_margins(),
                AccountAny::Cash(_) | AccountAny::Betting(_) | AccountAny::Wallet(_) => {
                    log::warn!("Maintenance margins not applicable for unleveraged account");
                    IndexMap::new()
                }
            },
        )
    }

    /// Returns the unrealized PnLs for all positions at the given venue.
    ///
    /// Calculates mark-to-market PnL based on current market prices.
    #[must_use]
    pub fn unrealized_pnls(
        &mut self,
        venue: &Venue,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<IndexMap<Currency, Money>> {
        let (unrealized_pnls, unpriced) =
            self.unrealized_pnls_with_missing(*venue, account_id, target_currency)?;

        if account_id.is_some() {
            self.update_missing_price_state(*venue, account_id.copied(), &unpriced);
        }

        if unpriced.is_empty() {
            Some(unrealized_pnls)
        } else {
            None
        }
    }

    fn unrealized_pnls_with_missing(
        &self,
        venue: Venue,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<(IndexMap<Currency, Money>, AHashSet<InstrumentId>)> {
        let instrument_ids = {
            let cache = self.cache.borrow();
            let positions = cache.positions_open(Some(&venue), None, None, account_id, None);

            if positions.is_empty() {
                return Some((IndexMap::new(), AHashSet::new()));
            }

            // IndexSet preserves the deterministic order of cache.positions
            // through the dedup so the returned currency map iterates in a
            // stable order across runs.
            let instrument_ids: IndexSet<InstrumentId> =
                positions.iter().map(|p| p.instrument_id).collect();

            instrument_ids
        };

        let mut unrealized_pnls: IndexMap<Currency, Money> = IndexMap::new();
        let mut unpriced: AHashSet<InstrumentId> = AHashSet::new();

        for instrument_id in instrument_ids {
            match self.unrealized_pnls_by_account(&instrument_id, None, account_id, target_currency)
            {
                Ok(pnls) => {
                    for pnl in pnls {
                        checked_add_money_map(&mut unrealized_pnls, pnl, "unrealized PnLs")?;
                    }
                }
                Err(UnrealizedPnlError::MissingInput) => {
                    unpriced.insert(instrument_id);
                }
                Err(UnrealizedPnlError::Invalid) => return None,
            }
        }

        Some((unrealized_pnls, unpriced))
    }

    /// Returns the realized PnLs for all positions at the given venue.
    ///
    /// Calculates total realized profit and loss from closed positions.
    #[must_use]
    pub fn realized_pnls(
        &mut self,
        venue: &Venue,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<IndexMap<Currency, Money>> {
        let instrument_ids = {
            let cache = self.cache.borrow();
            let positions = cache.positions(Some(venue), None, None, account_id, None);

            if positions.is_empty() {
                return Some(IndexMap::new()); // Nothing to calculate
            }

            let instrument_ids: IndexSet<InstrumentId> =
                positions.iter().map(|p| p.instrument_id).collect();

            instrument_ids
        };

        let mut realized_pnls: IndexMap<Currency, Money> = IndexMap::new();

        for instrument_id in instrument_ids {
            self.ensure_snapshot_pnls_cached_for(&instrument_id);
            for pnl in self.realized_pnls_by_account(&instrument_id, account_id, target_currency)? {
                checked_add_money_map(&mut realized_pnls, pnl, "realized PnLs")?;
            }
        }

        Some(realized_pnls)
    }

    #[must_use]
    pub fn net_exposures(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<IndexMap<Currency, Money>> {
        let cache = self.cache.borrow();

        if let Some(id) = account_id
            && cache.account(id).is_none()
        {
            log::error!("Cannot calculate net exposures: no account for {id}");
            return None;
        }

        if account_id.is_none() && cache.account_for_venue(venue).is_none() {
            let has_position_account = cache
                .positions(Some(venue), None, None, None, None)
                .iter()
                .any(|position| cache.account(&position.account_id).is_some());

            if !has_position_account {
                log::error!("Cannot calculate net exposures: no account registered for {venue}");
                return None;
            }
        }

        let instrument_ids: IndexSet<InstrumentId> = {
            let positions_open = cache.positions_open(Some(venue), None, None, account_id, None);
            if positions_open.is_empty() {
                return Some(IndexMap::new()); // Nothing to calculate
            }
            positions_open
                .iter()
                .map(|position| position.instrument_id)
                .collect()
        };
        drop(cache);

        let mut net_exposures = IndexMap::new();

        for instrument_id in instrument_ids {
            let exposure = self.net_exposure(&instrument_id, None, account_id, target_currency)?;
            if exposure.is_zero() {
                continue;
            }
            checked_add_money_map(&mut net_exposures, exposure, "net exposures")?;
        }

        Some(net_exposures)
    }

    #[must_use]
    pub fn unrealized_pnl(&mut self, instrument_id: &InstrumentId) -> Option<Money> {
        self.unrealized_pnl_for_account(instrument_id, None, None, None)
    }

    #[must_use]
    pub fn unrealized_pnl_for_account(
        &mut self,
        instrument_id: &InstrumentId,
        price: Option<Price>,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<Money> {
        let use_cache = price.is_none() && account_id.is_none() && target_currency.is_none();
        if use_cache {
            let has_open_position = !self
                .cache
                .borrow()
                .positions_open(None, Some(instrument_id), None, None, None)
                .is_empty();

            if !has_open_position
                && let Some(pnl) = self
                    .inner
                    .borrow()
                    .unrealized_pnls
                    .get(instrument_id)
                    .copied()
            {
                return Some(pnl);
            }
        }

        let pnl = self
            .aggregate_unrealized_pnl_by_account(instrument_id, price, account_id, target_currency)
            .ok()?;

        if use_cache {
            self.inner
                .borrow_mut()
                .unrealized_pnls
                .insert(*instrument_id, pnl);
        }
        Some(pnl)
    }

    #[must_use]
    pub fn realized_pnl(&mut self, instrument_id: &InstrumentId) -> Option<Money> {
        self.realized_pnl_for_account(instrument_id, None, None)
    }

    #[must_use]
    pub fn realized_pnl_for_account(
        &mut self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<Money> {
        self.ensure_snapshot_pnls_cached_for(instrument_id);
        self.aggregate_realized_pnl_by_account(instrument_id, account_id, target_currency)
    }

    /// Returns the total PnL for the given instrument ID.
    ///
    /// Total PnL = Realized PnL + Unrealized PnL
    #[must_use]
    pub fn total_pnl(&mut self, instrument_id: &InstrumentId) -> Option<Money> {
        self.total_pnl_for_account(instrument_id, None, None, None)
    }

    #[must_use]
    pub fn total_pnl_for_account(
        &mut self,
        instrument_id: &InstrumentId,
        price: Option<Price>,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<Money> {
        let realized = self.realized_pnl_for_account(instrument_id, account_id, target_currency)?;
        let unrealized =
            self.unrealized_pnl_for_account(instrument_id, price, account_id, target_currency)?;

        checked_add_money(realized, unrealized, "total PnL")
    }

    /// Returns the total PnLs for the given venue.
    ///
    /// Total PnL = Realized PnL + Unrealized PnL for each currency. Pass `account_id`
    /// to scope the aggregation to a single account when multiple accounts share the venue.
    #[must_use]
    pub fn total_pnls(
        &mut self,
        venue: &Venue,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<IndexMap<Currency, Money>> {
        let realized_pnls = self.realized_pnls(venue, account_id, target_currency)?;
        let unrealized_pnls = self.unrealized_pnls(venue, account_id, target_currency)?;

        let mut total_pnls = realized_pnls;
        for unrealized in unrealized_pnls.into_values() {
            checked_add_money_map(&mut total_pnls, unrealized, "total PnLs")?;
        }

        Some(total_pnls)
    }

    /// Returns the per-currency mark-to-market value of open positions at the given venue.
    ///
    /// For each open position the valuation uses the portfolio's internal price
    /// resolution, which prefers mark prices (when configured), falls back to
    /// side-appropriate bid/ask, then last trade, then the most recent bar close.
    /// Instruments without any available price are skipped and the venue is flagged
    /// for a no-price warning. Pass `account_id` to scope the aggregation to a
    /// single account when multiple accounts share the venue.
    /// Returns an empty map if a per-currency total exceeds [`Money`] bounds.
    #[must_use]
    pub fn mark_values(
        &mut self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<Currency, Money> {
        self.mark_values_with_mode(*venue, account_id, MarkValueMode::Gross)
    }

    /// Returns the per-currency total equity for the given venue.
    ///
    /// For cash accounts: `balance.total + Σ mark_value(open positions)` per currency.
    /// For calculated margin accounts: balance total plus signed mark values of premium-based
    /// positions and unrealized PnL of other open positions, per currency.
    /// For reported margin accounts: balance total plus unrealized PnL of all open positions,
    /// unless the last account state sets [`BALANCES_ARE_CASH_INFO_KEY`]. A cash balance then
    /// takes signed mark values of positions paid for with cash, nothing for fiat currency pairs
    /// and futures, and unrealized PnL of the other positions, plus the amounts under
    /// [`BALANCES_ACCRUED_INFO_KEY`].
    /// For a reported account whose last state sets [`BALANCES_ARE_EQUITY_INFO_KEY`]: the balance
    /// total alone. No position is valued, so no missing price is tracked.
    /// Calculated accounts have `calculate_account_state` enabled and update balances from fills.
    ///
    /// Without `account_id`, the account is the one issued under the venue. If there is none, it
    /// is the account of a position on the venue: an open position before a closed one, and among
    /// open ones an account with either key first, the lowest account ID when several do.
    ///
    /// A reported margin account with [`BALANCES_ARE_CASH_INFO_KEY`] counts its own open positions
    /// on every venue, so it can be queried at any of them or at the account venue. Any other account
    /// takes the positions on the queried venue, those of every account without `account_id`.
    /// Balances stay exact: only the added values round.
    ///
    /// Open-position instruments that cannot be priced are tracked via
    /// [`Portfolio::missing_price_instruments`] (and warned once) under the queried venue for all
    /// account types, so equity understatement does not go unnoticed. Pass `account_id` to scope
    /// the aggregation to a single account when multiple accounts share the venue. A query that
    /// takes an account reporting cash records them as that account's.
    /// Venue-wide queries select mark or PnL valuation by each position's owning account.
    /// Returns an empty map if a per-currency total exceeds [`Money`] bounds.
    #[must_use]
    pub fn equity(
        &mut self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<Currency, Money> {
        let cache = self.cache.borrow();
        let account = match account_id {
            Some(id) => cache.account(id),
            None => cache.account_for_venue(venue).or_else(|| {
                venue_position_account_id(&cache, *venue).and_then(|id| cache.account(&id))
            }),
        };

        let Some(account) = account else {
            return IndexMap::new();
        };

        let mut equity = account.balances_total();

        if account_reports_equity(&account) {
            set_missing_prices(
                &mut self.inner.borrow_mut().venues_missing_price_elsewhere,
                *venue,
                Some(account.id()),
                &AHashSet::new(),
            );
            return equity;
        }

        let is_margin = matches!(&*account, AccountAny::Margin(_));
        let cash_account_id = account_reports_cash(&account).then(|| account.id());
        let venue_account_id = cash_account_id.or(account_id.copied());
        let mut venues = IndexSet::from([*venue]);
        let mut unpriced = AHashSet::new();

        if let Some(id) = cash_account_id {
            let inner = self.inner.borrow();
            let tracked = inner
                .venues_missing_price
                .get(venue)
                .and_then(|by_account| by_account.get(&Some(id)));

            for position in cache.positions_open(None, None, None, Some(&id), None) {
                let instrument_id = position.instrument_id;
                venues.insert(instrument_id.venue);

                // Equity skips these positions, so it cannot resolve a missing PnL price
                if tracked.is_some_and(|ids| ids.contains(&instrument_id))
                    && position_is_in_cash_balance(&position, &cache)
                {
                    unpriced.insert(instrument_id);
                }
            }
        }

        let mut values = IndexMap::new();
        let mut venue_has_positions = false;

        for scope_venue in venues {
            let has_positions = if is_margin {
                self.accumulate_margin_equity(
                    scope_venue,
                    venue_account_id.as_ref(),
                    &mut values,
                    &mut unpriced,
                )
            } else {
                self.accumulate_mark_values(
                    scope_venue,
                    venue_account_id.as_ref(),
                    &mut values,
                    &mut unpriced,
                    MarkValueMode::Equity,
                )
            };

            let Some(has_positions) = has_positions else {
                return IndexMap::new();
            };

            if scope_venue == *venue {
                venue_has_positions = has_positions;
            }
        }

        let (unpriced, elsewhere): (AHashSet<InstrumentId>, AHashSet<InstrumentId>) =
            unpriced.into_iter().partition(|id| id.venue == *venue);
        self.warn_missing_prices(*venue, &elsewhere);
        set_missing_prices(
            &mut self.inner.borrow_mut().venues_missing_price_elsewhere,
            *venue,
            Some(account.id()),
            &elsewhere,
        );

        if venue_has_positions
            || cache.positions_open_count(Some(venue), None, None, account_id, None) > 0
        {
            // Equity of one account alone says nothing about the prices of another's holdings
            self.update_missing_price_state(*venue, venue_account_id, &unpriced);
        } else {
            self.clear_missing_price_state(*venue, account_id.copied());
        }

        if add_accrued_balances(&account, &cache, &mut values).is_none() {
            return IndexMap::new();
        }

        match add_amounts(&mut equity, values, is_margin) {
            Some(()) => equity,
            None => IndexMap::new(),
        }
    }

    /// Builds a [`PortfolioSnapshot`] for the given account at the current clock time.
    ///
    /// Unrealized PnL and mark values span the venues the account currently
    /// holds open positions on; realized PnL spans every venue the account has
    /// touched (open or closed) so a multi-venue account where one venue is
    /// now flat still reports its accumulated realized PnL. Returns `None` if
    /// no account is registered or exact PnL or equity valuation fails, such as a
    /// per-currency total exceeding [`Money`] bounds.
    ///
    /// Unpriced open positions are also recorded in the missing-price tracker
    /// under the account's scope (see [`Portfolio::missing_price_instruments`]).
    #[must_use]
    pub fn build_snapshot(&mut self, account_id: &AccountId) -> Option<PortfolioSnapshot> {
        self.build_snapshot_inner(*account_id, true)
    }

    fn build_snapshot_inner(
        &mut self,
        account_id: AccountId,
        track_missing_prices: bool,
    ) -> Option<PortfolioSnapshot> {
        let account_id = &account_id;
        // The snapshot reads only current balances and margins, so skip copying the account
        // event history, which grows with every account state
        let account = self
            .cache
            .borrow()
            .account_ref(account_id)
            .map(|account| account.clone_without_events())?;

        let balances: Vec<AccountBalance> = account.balances().into_values().collect();

        // Collect venues the account has touched. `open_venues` drives the
        // unrealized PnL and mark-value sums; `all_venues` extends to closed
        // positions so realized PnL on a venue with no open exposure (a
        // multi-venue account where one venue is now flat) still rolls up.
        let (open_venues, mut valuation_instrument_ids, mut valuation_price_keys) = {
            let cache = self.cache.borrow();
            let positions = cache.positions_open(None, None, None, Some(account_id), None);
            let venues: AHashSet<Venue> = positions
                .iter()
                .map(|position| position.instrument_id.venue)
                .collect();
            let instrument_ids: AHashSet<InstrumentId> = positions
                .iter()
                .map(|position| position.instrument_id)
                .collect();
            let price_keys: AHashSet<(InstrumentId, PositionSide)> = positions
                .iter()
                .map(|position| (position.instrument_id, position.side))
                .collect();
            (venues, instrument_ids, price_keys)
        };

        let margins: Vec<MarginBalance> = match &account {
            AccountAny::Margin(margin) => {
                valuation_instrument_ids.extend(margin.option_variations().map(|(id, _)| id));
                margin
                    .margins
                    .values()
                    .copied()
                    .chain(margin.account_margins.values().copied())
                    .collect()
            }
            AccountAny::Cash(_) | AccountAny::Betting(_) | AccountAny::Wallet(_) => Vec::new(),
        };

        let all_venues: AHashSet<Venue> = self
            .cache
            .borrow()
            .positions(None, None, None, Some(account_id), None)
            .iter()
            .map(|p| p.instrument_id.venue)
            .collect();
        let mut unrealized: IndexMap<Currency, Money> = IndexMap::new();
        let mut realized: IndexMap<Currency, Money> = IndexMap::new();
        let mut snapshot_unpriced = AHashMap::new();

        let pnl_result = open_venues.iter().try_for_each(|venue| {
            let (unrealized_pnls, venue_unpriced) =
                self.unrealized_pnls_with_missing(*venue, Some(account_id), None)?;

            snapshot_unpriced.insert(*venue, venue_unpriced);

            unrealized_pnls.into_values().try_for_each(|money| {
                checked_add_money_map(&mut unrealized, money, "snapshot unrealized PnL")
            })
        });

        let equity = pnl_result.and_then(|()| {
            self.calculate_snapshot_equity(
                &account,
                &open_venues,
                &unrealized,
                &mut snapshot_unpriced,
            )
        });

        if track_missing_prices {
            for (venue, unpriced) in &snapshot_unpriced {
                self.update_missing_price_state(*venue, Some(*account_id), unpriced);
            }
        }

        let equity = equity?;

        for venue in &all_venues {
            let realized_pnls = match self.realized_pnls(venue, Some(account_id), None) {
                Some(pnls) => pnls,
                None if !self.has_nonzero_realized_pnl(*venue, *account_id) => IndexMap::new(),
                None => return None,
            };

            for money in realized_pnls.into_values() {
                checked_add_money_map(&mut realized, money, "snapshot realized PnL")?;
            }
        }

        let base_currency_equity = if !self.config.convert_to_account_base_currency {
            None
        } else if let Some(currency) = account.base_currency() {
            equity.get(&currency).copied()
        } else if equity.len() > 1 {
            self.convert_equity_to_funding_currency(
                &account,
                &equity,
                &mut valuation_price_keys,
                &mut snapshot_unpriced,
            )
        } else {
            None
        };
        valuation_instrument_ids.extend(valuation_price_keys.iter().map(|(id, _)| *id));

        let (mut stale_instruments, mut stale_currencies, mut unpriced_instruments) = {
            let inner = self.inner.borrow();
            let stale_instruments = inner
                .stale_prices
                .iter()
                .filter(|key| valuation_price_keys.contains(key))
                .map(|(instrument_id, _)| *instrument_id)
                .collect::<AHashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            let stale_currencies = account
                .base_currency()
                .map_or_else(Vec::new, |base_currency| {
                    inner
                        .stale_xrates
                        .iter()
                        .filter(|(venue, _, target)| {
                            open_venues.contains(venue) && *target == base_currency
                        })
                        .map(|(_, source, _)| *source)
                        .collect::<AHashSet<_>>()
                        .into_iter()
                        .collect()
                });

            let unpriced_instruments: Vec<InstrumentId> = snapshot_unpriced
                .values()
                .flatten()
                .filter(|instrument_id| valuation_instrument_ids.contains(instrument_id))
                .copied()
                .collect();
            (stale_instruments, stale_currencies, unpriced_instruments)
        };
        stale_instruments.sort_unstable();
        stale_currencies.sort_unstable_by_key(|currency| currency.code);
        unpriced_instruments.sort_unstable();
        let is_stale = !stale_instruments.is_empty()
            || !stale_currencies.is_empty()
            || !unpriced_instruments.is_empty();

        let unrealized_pnls: Vec<Money> = unrealized.into_values().collect();
        let realized_pnls: Vec<Money> = realized.into_values().collect();
        let total_equity: Vec<Money> = equity.into_values().collect();

        let ts_now = self.clock.borrow().timestamp_ns();

        Some(PortfolioSnapshot::new(
            account.id(),
            account.account_type(),
            account.base_currency(),
            balances,
            margins,
            unrealized_pnls,
            realized_pnls,
            total_equity,
            base_currency_equity,
            is_stale,
            stale_instruments,
            stale_currencies,
            unpriced_instruments,
            UUID4::new(),
            ts_now,
            ts_now,
        ))
    }

    /// Converts the equity of a cash or wallet account to the one currency it was funded with.
    ///
    /// A spot purchase splits account equity across two currencies, so no single entry of
    /// `equity` is the account value. Each other currency is valued like a position in that
    /// asset, using its spot pair into the funding currency and the usual price fallbacks.
    ///
    /// Returns `None` if the account was funded in several currencies, or if a held currency has
    /// no spot pair or price. An unpriced pair is added to `unpriced`.
    fn convert_equity_to_funding_currency(
        &self,
        account: &AccountAny,
        equity: &IndexMap<Currency, Money>,
        price_keys: &mut AHashSet<(InstrumentId, PositionSide)>,
        unpriced: &mut AHashMap<Venue, AHashSet<InstrumentId>>,
    ) -> Option<Money> {
        // Reported margin equity counts a spot holding in both its balance and unrealized PnL
        if !matches!(account, AccountAny::Cash(_) | AccountAny::Wallet(_)) {
            return None;
        }

        let starting_balances = account.starting_balances();
        let mut funding = starting_balances.values().filter(|money| !money.is_zero());
        let target = funding.next()?.currency;
        if funding.next().is_some() {
            return None;
        }

        // Resolve every pair first so the flagged instruments do not depend on balance order
        let spot_pairs = self.spot_pairs(account.id().get_issuer(), target, equity);
        let holdings = equity
            .values()
            .filter(|money| !money.is_zero() && money.currency != target)
            .map(|money| Some((money, spot_pairs.get(&money.currency)?)))
            .collect::<Option<Vec<_>>>()?;
        let mut total = equity.get(&target)?.as_decimal();
        let mut is_priced = true;

        for (money, instrument_ids) in holdings {
            let side = if money.is_positive() {
                PositionSide::Long
            } else {
                PositionSide::Short
            };

            // Only the selected pair contributes to the snapshot's price metadata.
            if let Some((instrument_id, price)) = instrument_ids
                .iter()
                .find_map(|id| self.price_for_side(id, side).map(|price| (*id, price)))
            {
                price_keys.insert((instrument_id, side));
                let value = money.as_decimal().checked_mul(price.as_decimal())?;
                total = total.checked_add(value)?;
            } else {
                let instrument_id = *instrument_ids.first()?;
                price_keys.insert((instrument_id, side));
                unpriced
                    .entry(instrument_id.venue)
                    .or_default()
                    .insert(instrument_id);
                is_priced = false;
            }
        }

        if !is_priced {
            return None;
        }

        Money::from_decimal_native(total, target).ok()
    }

    /// Returns spot instruments into `quote` for each currency in `equity`, sorted by
    /// preference for the `account_venue`, then by instrument ID.
    fn spot_pairs(
        &self,
        account_venue: Venue,
        quote: Currency,
        equity: &IndexMap<Currency, Money>,
    ) -> AHashMap<Currency, Vec<InstrumentId>> {
        let cache = self.cache.borrow();
        let preference = |id: &InstrumentId| (id.venue != account_venue, *id);
        let mut spot_pairs: AHashMap<Currency, Vec<InstrumentId>> = AHashMap::new();

        for instrument_id in cache.instrument_ids(None) {
            let Some(instrument) = cache.instrument(instrument_id) else {
                continue;
            };

            if instrument.instrument_class() != InstrumentClass::Spot
                || instrument.quote_currency() != quote
            {
                continue;
            }

            if let Some(base) = instrument.base_currency()
                && equity.contains_key(&base)
            {
                spot_pairs.entry(base).or_default().push(*instrument_id);
            }
        }

        for instrument_ids in spot_pairs.values_mut() {
            instrument_ids.sort_unstable_by_key(preference);
        }

        spot_pairs
    }

    fn calculate_snapshot_equity(
        &self,
        account: &AccountAny,
        open_venues: &AHashSet<Venue>,
        unrealized: &IndexMap<Currency, Money>,
        snapshot_unpriced: &mut AHashMap<Venue, AHashSet<InstrumentId>>,
    ) -> Option<IndexMap<Currency, Money>> {
        let account_id = account.id();
        let mut equity: IndexMap<Currency, Money> = account.balances_total().into_iter().collect();

        // `account` carries no events, so the balance markers come from the cached account
        if self
            .cache
            .borrow()
            .account_ref(&account_id)
            .is_some_and(|account| account_reports_equity(&account))
        {
            return Some(equity);
        }

        let adds_unrealized = matches!(account, AccountAny::Margin(_))
            && !account.calculated_account_state()
            && !self
                .cache
                .borrow()
                .account_ref(&account_id)
                .is_some_and(|account| account_reports_cash(&account));

        if adds_unrealized {
            for value in unrealized.values() {
                checked_add_money_map(&mut equity, *value, "snapshot equity")?;
            }

            return Some(equity);
        }

        let mut margin_equity = matches!(account, AccountAny::Margin(_)).then(IndexMap::new);

        let variation_venues = match account {
            AccountAny::Margin(account) => account
                .option_variations()
                .map(|(id, _)| id.venue)
                .filter(|venue| !open_venues.contains(venue))
                .collect::<AHashSet<_>>(),
            _ => AHashSet::new(),
        };

        for venue in open_venues.iter().chain(&variation_venues) {
            let mut values = IndexMap::new();
            let venue_unpriced = snapshot_unpriced.entry(*venue).or_default();

            match account {
                AccountAny::Margin(_) => {
                    self.accumulate_margin_equity(
                        *venue,
                        Some(&account_id),
                        margin_equity.as_mut().unwrap_or(&mut values),
                        venue_unpriced,
                    )?;
                }
                AccountAny::Cash(_) | AccountAny::Betting(_) | AccountAny::Wallet(_) => {
                    self.accumulate_mark_values(
                        *venue,
                        Some(&account_id),
                        &mut values,
                        venue_unpriced,
                        MarkValueMode::Equity,
                    )?;
                }
            }

            if margin_equity.is_none() {
                add_amounts(&mut equity, values, false)?;
            }
        }

        if let Some(mut values) = margin_equity {
            let cache = self.cache.borrow();
            if let Some(account) = cache.account_ref(&account_id) {
                add_accrued_balances(&account, &cache, &mut values)?;
            }

            add_amounts(&mut equity, values, true)?;
        }

        Some(equity)
    }

    fn has_nonzero_realized_pnl(&self, venue: Venue, account_id: AccountId) -> bool {
        let cache = self.cache.borrow();
        cache
            .positions(Some(&venue), None, None, Some(&account_id), None)
            .iter()
            .any(|position| position.realized_pnl.is_some_and(|pnl| !pnl.is_zero()))
            || cache
                .position_snapshots(None, Some(&account_id))
                .iter()
                .any(|position| {
                    position.instrument_id.venue == venue
                        && position.realized_pnl.is_some_and(|pnl| !pnl.is_zero())
                })
    }

    /// Returns the recorded portfolio snapshots for the given account, in order of emission.
    ///
    /// With `equity_curve` enabled, snapshots are recorded at account registration, every
    /// UTC midnight including while flat, and shutdown. Setting `snapshot_interval_ms` adds
    /// fine-grained samples while the account holds an open position. The ring is bounded;
    /// long-lived live deployments should consume snapshots via the message bus instead of
    /// relying on this buffer. Cleared on [`Portfolio::reset`].
    #[must_use]
    pub fn snapshots(&self, account_id: &AccountId) -> Vec<PortfolioSnapshot> {
        self.inner
            .borrow()
            .portfolio_snapshots
            .get(account_id)
            .map_or_default(|ring| ring.iter().cloned().collect())
    }

    /// Returns the first error from a cash, betting, or wallet account rejecting a fill's
    /// balances, such as a balance that would become negative without borrowing.
    ///
    /// The fill's balances are not applied. Cleared on [`Portfolio::reset`].
    #[doc(hidden)]
    #[must_use]
    pub fn balance_error(&self) -> Option<String> {
        self.inner.borrow().balance_error.clone()
    }

    /// Records one final equity-curve sample for every registered account and stops its timer.
    ///
    /// Has no effect when `equity_curve` is disabled. Calling this method more than once
    /// before [`Portfolio::reset`] has no effect.
    pub fn finalize_equity_curve(&mut self) {
        if !self.config.equity_curve {
            return;
        }

        let account_ids = {
            let mut inner = self.inner.borrow_mut();
            if inner.equity_curve_finalized {
                return;
            }
            inner.equity_curve_finalized = true;
            inner
                .equity_curve_accounts
                .iter()
                .copied()
                .collect::<Vec<_>>()
        };
        let ts_event = self.clock.borrow().timestamp_ns();

        for account_id in account_ids {
            emit_snapshot(
                &self.cache,
                &self.clock,
                &self.inner,
                self.config,
                account_id,
                ts_event,
                false,
            );
            self.clock
                .borrow_mut()
                .cancel_timer(&equity_curve_timer_name(account_id));
        }
    }

    /// Returns the instruments currently flagged as unpriceable for the given venue and account.
    ///
    /// An entry is added the first time [`Portfolio::mark_values`] cannot value an open position
    /// because its price is missing or its notional is invalid (after also emitting a warn log),
    /// and removed once the instrument can be valued again so a subsequent drop re-warns.
    #[must_use]
    pub fn missing_price_instruments(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> Vec<InstrumentId> {
        let inner = self.inner.borrow();
        let mut ids: Vec<InstrumentId> = [
            &inner.venues_missing_price,
            &inner.venues_missing_price_elsewhere,
        ]
        .into_iter()
        .filter_map(|tracked| tracked.get(venue))
        .flatten()
        .filter(|(owner, _)| account_id.is_none_or(|id| **owner == Some(*id)))
        .flat_map(|(_, ids)| ids.iter().copied())
        .collect::<AHashSet<_>>()
        .into_iter()
        .collect();
        // Sort so the public Vec is deterministic even though the underlying
        // tracking set is AHash-backed.
        ids.sort();
        ids
    }

    fn update_missing_price_state(
        &self,
        venue: Venue,
        account_id: Option<AccountId>,
        unpriced: &AHashSet<InstrumentId>,
    ) {
        self.warn_missing_prices(venue, unpriced);
        set_missing_prices(
            &mut self.inner.borrow_mut().venues_missing_price,
            venue,
            account_id,
            unpriced,
        );
    }

    // Warns once for each instrument which nothing under the venue tracks yet
    fn warn_missing_prices(&self, venue: Venue, unpriced: &AHashSet<InstrumentId>) {
        let inner = self.inner.borrow();
        let tracked: AHashSet<InstrumentId> = [
            &inner.venues_missing_price,
            &inner.venues_missing_price_elsewhere,
        ]
        .into_iter()
        .filter_map(|tracked| tracked.get(&venue))
        .flat_map(|observations| observations.values())
        .flatten()
        .copied()
        .collect();

        // Sort first so the warn-log sequence is deterministic across runs.
        let mut ids: Vec<InstrumentId> = unpriced.iter().copied().collect();
        ids.sort();
        for instrument_id in ids {
            if !tracked.contains(&instrument_id) {
                log::warn!(
                    "Cannot value open position {instrument_id}; ensure its notional inputs are \
                    valid and subscribe to quotes, trades, or bars for continuous mark-to-market \
                    equity"
                );
            }
        }
    }

    fn clear_missing_price_state(&self, venue: Venue, account_id: Option<AccountId>) {
        let mut inner = self.inner.borrow_mut();
        let Some(account_id) = account_id else {
            inner.venues_missing_price.remove(&venue);
            return;
        };
        let remove_venue = if let Some(observations) = inner.venues_missing_price.get_mut(&venue) {
            observations.remove(&Some(account_id));
            observations.is_empty()
        } else {
            false
        };

        if remove_venue {
            inner.venues_missing_price.remove(&venue);
        }
    }

    fn mark_values_with_mode(
        &self,
        venue: Venue,
        account_id: Option<&AccountId>,
        mode: MarkValueMode,
    ) -> IndexMap<Currency, Money> {
        let mut values: IndexMap<Currency, Decimal> = IndexMap::new();
        let mut unpriced: AHashSet<InstrumentId> = AHashSet::new();

        let Some(has_positions) =
            self.accumulate_mark_values(venue, account_id, &mut values, &mut unpriced, mode)
        else {
            return IndexMap::new();
        };

        if has_positions {
            self.update_missing_price_state(venue, account_id.copied(), &unpriced);
        } else {
            self.clear_missing_price_state(venue, account_id.copied());
        }

        decimal_map_to_money(values, Money::from_decimal).unwrap_or_default()
    }

    fn accumulate_margin_equity(
        &self,
        venue: Venue,
        account_id: Option<&AccountId>,
        values: &mut IndexMap<Currency, Decimal>,
        unpriced: &mut AHashSet<InstrumentId>,
    ) -> Option<bool> {
        let mut instrument_ids = IndexSet::new();
        let mut instrument_accounts_reported = IndexSet::new();
        let mut has_marks = false;

        let has_positions = {
            let cache = self.cache.borrow();
            let mut positions: Vec<_> = cache
                .iter_position_open_ids(Some(&venue), None, None, account_id)
                .map(|id| {
                    cache
                        .position(&id)
                        .expect("Open position is not in the cache")
                })
                .collect();

            positions.sort_unstable_by_key(|position| position.id);

            let reports_cash = scope_reports_cash(account_id, &cache);

            for position in &positions {
                if position_uses_option_variation(position, &cache)
                    || reports_cash && position_is_in_cash_balance(position, &cache)
                {
                    continue;
                }

                if position_uses_margin_mark(position, reports_cash, &cache) {
                    has_marks = true;
                } else if position.instrument_class.is_premium_based() {
                    instrument_accounts_reported
                        .insert((position.instrument_id, position.account_id));
                } else {
                    instrument_ids.insert(position.instrument_id);
                }
            }

            !positions.is_empty()
        };

        if has_marks {
            self.accumulate_mark_values(
                venue,
                account_id,
                values,
                unpriced,
                MarkValueMode::Margin,
            )?;
        }

        let instruments = instrument_ids
            .into_iter()
            .map(|id| (id, account_id.copied()))
            .chain(
                instrument_accounts_reported
                    .into_iter()
                    .map(|(id, account)| (id, Some(account))),
            );

        for (instrument_id, pnl_account_id) in instruments {
            let pnl =
                self.calculate_unrealized_pnl(&instrument_id, None, pnl_account_id.as_ref(), None);

            match pnl {
                Some(pnl) => {
                    checked_add_decimal_map(values, pnl.currency, pnl.as_decimal())?;
                }
                None => {
                    unpriced.insert(instrument_id);
                }
            }
        }

        Some(
            self.accumulate_option_variation(venue, account_id, values, unpriced)? || has_positions,
        )
    }

    fn accumulate_option_variation(
        &self,
        venue: Venue,
        account_id: Option<&AccountId>,
        values: &mut IndexMap<Currency, Decimal>,
        unpriced: &mut AHashSet<InstrumentId>,
    ) -> Option<bool> {
        let cache = self.cache.borrow();
        let mut accounts: Vec<_> = match account_id {
            Some(id) => cache.account_ref(id).into_iter().collect(),
            None => cache.accounts_all_refs().collect(),
        };

        accounts.sort_unstable_by_key(|account| account.id());

        let variations = accounts
            .iter()
            .filter_map(|account| match &**account {
                AccountAny::Margin(margin) if margin.calculate_account_state => Some(margin),
                _ => None,
            })
            .flat_map(|account| {
                account
                    .option_variations()
                    .filter(move |(id, _)| id.venue == venue)
                    .map(|(id, variation)| (account.id, id, variation))
            });

        let mut has_variation = false;

        for (owner, instrument_id, variation) in variations {
            let Some(instrument) = cache.instrument(&instrument_id) else {
                unpriced.insert(instrument_id);
                has_variation = true;
                continue;
            };

            let positions =
                cache.positions_open(None, Some(&instrument_id), None, Some(&owner), None);

            let pnl = variation
                .pending_equity(instrument, positions.iter().map(|p| &**p), |p| {
                    self.get_price(p)
                })
                .inspect_err(|e| {
                    log::error!("Cannot value option variation for {instrument_id}: {e}");
                })
                .ok()
                .flatten();

            match pnl {
                Some(pnl) if !pnl.is_zero() => {
                    checked_add_decimal_map(values, pnl.currency, pnl.as_decimal())?;
                    has_variation = true;
                }
                Some(_) => (),
                None => {
                    unpriced.insert(instrument_id);
                    has_variation = true;
                }
            }
        }

        Some(has_variation)
    }

    // A flat venue clears the tracker. Overflow invalidates the valuation instead.
    fn accumulate_mark_values(
        &self,
        venue: Venue,
        account_id: Option<&AccountId>,
        values: &mut IndexMap<Currency, Decimal>,
        unpriced: &mut AHashSet<InstrumentId>,
        mode: MarkValueMode,
    ) -> Option<bool> {
        let cache = self.cache.borrow();
        let mut positions = cache.positions_open(Some(&venue), None, None, account_id, None);
        if positions.is_empty() {
            return Some(false);
        }

        let valuation_account = account_id.map_or_else(
            || {
                cache
                    .account_for_venue(&venue)
                    .or_else(|| positions.first().and_then(|p| cache.account(&p.account_id)))
            },
            |id| cache.account(id),
        );

        let equity_account_id = if mode == MarkValueMode::Equity {
            valuation_account.as_ref().map(|a| a.id())
        } else {
            None
        };
        let mut xrate_cache: AHashMap<Currency, Option<Decimal>> = AHashMap::new();

        let reports_cash = scope_reports_cash(account_id, &cache);
        positions.retain(|p| {
            mode != MarkValueMode::Margin || position_uses_margin_mark(p, reports_cash, &cache)
        });

        for position in positions {
            let sign = match position.side {
                PositionSide::Long => Decimal::ONE,
                PositionSide::Short => Decimal::NEGATIVE_ONE,
                PositionSide::Flat => continue,
            };

            let instrument = match cache.instrument(&position.instrument_id) {
                Some(i) => i,
                None => {
                    unpriced.insert(position.instrument_id);
                    continue;
                }
            };

            let position_account = cache.account(&position.account_id);
            let base_currency_is_credited = mode == MarkValueMode::Equity
                && equity_account_id == Some(position.account_id)
                && position_account.as_ref().is_some_and(|account| {
                    matches!(&**account, AccountAny::Cash(_) | AccountAny::Wallet(_))
                        && account.base_currency().is_none()
                        && position.base_currency.is_some_and(|base| {
                            position.settlement_currency != base
                                && account.balances().contains_key(&base)
                        })
                });

            if base_currency_is_credited {
                continue;
            }

            let price = match self.get_price(&position) {
                Some(p) => p,
                None => {
                    unpriced.insert(position.instrument_id);
                    continue;
                }
            };

            let notional = match position.try_notional_value(price) {
                Ok(notional) => notional,
                Err(e) => {
                    log::error!(
                        "Cannot calculate mark value: invalid notional value for {}: {e}",
                        position.instrument_id
                    );
                    unpriced.insert(position.instrument_id);
                    continue;
                }
            };
            let cost_currency = notional.currency;

            let conversion = valuation_account.as_ref().and_then(|account| {
                self.conversion_base_currency(account)
                    .map(|currency| (account, currency))
            });

            let (xrate, currency) = if let Some((account, base_currency)) = conversion {
                let xrate_opt = *xrate_cache.entry(cost_currency).or_insert_with(|| {
                    self.calculate_xrate_to_base(instrument, account, cost_currency)
                });
                let xrate = match xrate_opt {
                    Some(x) => x,
                    None => {
                        unpriced.insert(position.instrument_id);
                        continue;
                    }
                };
                (xrate, base_currency)
            } else {
                (Decimal::ONE, cost_currency)
            };

            // Sum exact Decimals; the caller rounds once so sub-precision positions survive
            let Some(value) = notional.as_decimal().checked_mul(xrate) else {
                log::error!(
                    "Cannot convert mark value for {} to {currency}: Decimal overflow",
                    position.instrument_id
                );
                return None;
            };

            checked_add_decimal_map(values, currency, value * sign)?;
        }

        Some(true)
    }

    #[must_use]
    pub fn net_exposure(
        &self,
        instrument_id: &InstrumentId,
        price: Option<Price>,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<Money> {
        let cache = self.cache.borrow();

        let instrument = if let Some(instrument) = cache.instrument(instrument_id) {
            instrument
        } else {
            log::error!("Cannot calculate net exposure: no instrument for {instrument_id}");
            return None;
        };

        if let Some(account_id) = account_id
            && cache.account(account_id).is_none()
        {
            log::error!("Cannot calculate net exposure: no account for {account_id}");
            return None;
        }

        let positions_open =
            cache.positions_open(None, Some(instrument_id), None, account_id, None);

        if positions_open.is_empty() {
            return Some(Money::zero(
                target_currency.unwrap_or_else(|| instrument.cost_currency()),
            ));
        }

        let mut net_exposure = Decimal::ZERO;
        let mut output_currency = target_currency;
        let mut native_currency: Option<Currency> = None;

        for position in &positions_open {
            let sign = match position.side {
                PositionSide::Long => Decimal::ONE,
                PositionSide::Short => Decimal::NEGATIVE_ONE,
                PositionSide::Flat => {
                    log::error!(
                        "Cannot calculate net exposure: position is flat for {}",
                        position.instrument_id
                    );
                    continue; // Nothing to calculate
                }
            };

            // Get account for THIS position
            let account = if let Some(account) = cache.account(&position.account_id) {
                account
            } else if account_id.is_none()
                && let Some(account) = cache.account_for_venue(&instrument.id().venue)
            {
                account
            } else {
                log::error!(
                    "Cannot calculate net exposure: no account for {}",
                    position.account_id
                );
                return None;
            };

            let base_currency = self.conversion_base_currency(&account);

            // Validate consistent base currency across accounts when the caller did not select a
            // target. An explicit target provides the common aggregation currency instead.
            if target_currency.is_none()
                && let Some(base) = base_currency
            {
                match output_currency {
                    None => {
                        output_currency = Some(base);
                    }
                    Some(first) if first != base => {
                        log::error!(
                            "Cannot calculate net exposure: accounts have different base \
                            currencies ({first} vs {base}); multi-account aggregation requires \
                            consistent base currencies"
                        );
                        return None;
                    }
                    _ => {}
                }
            }

            let price = price.or_else(|| self.get_price(position))?;
            let notional_value = match position.try_notional_value(price) {
                Ok(notional) => notional,
                Err(e) => {
                    log::error!(
                        "Cannot calculate net exposure: invalid notional value for {}: {e}",
                        position.instrument_id
                    );
                    return None;
                }
            };
            let source_currency = notional_value.currency;

            if target_currency.is_some() {
                match native_currency {
                    None => native_currency = Some(source_currency),
                    Some(first) if first != source_currency => {
                        log::error!(
                            "Cannot calculate net exposure: positions have different cost \
                            currencies ({first} vs {source_currency})"
                        );
                        return None;
                    }
                    _ => {}
                }

                let Some(signed) = notional_value.as_decimal().checked_mul(sign) else {
                    log::error!("Cannot calculate net exposure: signed notional overflow");
                    return None;
                };
                let Some(updated) = net_exposure.checked_add(signed) else {
                    log::error!("Cannot calculate net exposure: total overflow");
                    return None;
                };
                net_exposure = updated;
                continue;
            }

            if base_currency.is_none() {
                match output_currency {
                    None => output_currency = Some(source_currency),
                    Some(first) if first != source_currency => {
                        log::error!(
                            "Cannot calculate net exposure: positions have different cost \
                            currencies ({first} vs {source_currency})"
                        );
                        return None;
                    }
                    _ => {}
                }
            }

            let xrate = self.calculate_xrate_to_base(instrument, &account, source_currency);
            let xrate = if let Some(xrate) = xrate {
                xrate
            } else {
                log::error!(
                    "Cannot calculate net exposures: insufficient data for {}/{:?}",
                    source_currency,
                    account.base_currency()
                );
                return None;
            };

            let Some(converted) = notional_value.as_decimal().checked_mul(xrate) else {
                log::error!("Cannot calculate net exposure: currency conversion overflow");
                return None;
            };
            let Some(signed) = converted.checked_mul(sign) else {
                log::error!("Cannot calculate net exposure: signed notional overflow");
                return None;
            };
            let Some(updated) = net_exposure.checked_add(signed) else {
                log::error!("Cannot calculate net exposure: total overflow");
                return None;
            };
            net_exposure = updated;
        }

        // Net exposure is reported as a magnitude once opposing sides are netted
        let mut net_exposure = if net_exposure.is_sign_negative() {
            let Some(value) = net_exposure.checked_mul(Decimal::NEGATIVE_ONE) else {
                log::error!("Cannot calculate net exposure: absolute value overflow");
                return None;
            };
            value
        } else {
            net_exposure
        };

        if let Some(target_currency) = target_currency {
            if net_exposure == Decimal::ZERO {
                return Some(Money::zero(target_currency));
            }

            let source_currency = native_currency.unwrap_or_else(|| instrument.cost_currency());
            let Some(xrate) = self.calculate_xrate(
                instrument.id().venue,
                source_currency,
                target_currency,
                false,
            ) else {
                log::error!(
                    "Cannot calculate net exposure: insufficient data for {source_currency}/{target_currency}"
                );
                return None;
            };
            let Some(converted) = net_exposure.checked_mul(xrate) else {
                log::error!("Cannot calculate net exposure: currency conversion overflow");
                return None;
            };
            net_exposure = converted.round_dp(u32::from(target_currency.precision));
        }

        let output_currency = output_currency.unwrap_or_else(|| instrument.cost_currency());
        match Money::from_decimal(net_exposure, output_currency) {
            Ok(money) => Some(money),
            Err(e) => {
                log::error!("Cannot calculate net exposure: {e}");
                None
            }
        }
    }

    #[must_use]
    pub fn net_position(&self, instrument_id: &InstrumentId) -> Decimal {
        self.inner
            .borrow()
            .net_positions
            .get(instrument_id)
            .copied()
            .unwrap_or(Decimal::ZERO)
    }

    #[must_use]
    pub fn is_net_long(&self, instrument_id: &InstrumentId) -> bool {
        self.net_position(instrument_id) > Decimal::ZERO
    }

    #[must_use]
    pub fn is_net_short(&self, instrument_id: &InstrumentId) -> bool {
        self.net_position(instrument_id) < Decimal::ZERO
    }

    #[must_use]
    pub fn is_net_flat(&self, instrument_id: &InstrumentId) -> bool {
        self.net_position(instrument_id) == Decimal::ZERO
    }

    #[must_use]
    pub fn is_completely_net_flat(&self) -> bool {
        for net_position in self.inner.borrow().net_positions.values() {
            if *net_position != Decimal::ZERO {
                return false;
            }
        }
        true
    }

    /// Initializes account margin based on existing open orders.
    ///
    /// Cash and margin accounts with `calculate_account_state` disabled retain reported balances
    /// and reservations.
    ///
    /// # Panics
    ///
    /// Panics if updating the cache with a mutated account fails.
    pub fn initialize_orders(&mut self) {
        let mut initialized = true;
        let orders_and_instruments = {
            let cache = self.cache.borrow();

            let mut instruments_with_orders = Vec::new();

            // Ordered so margin recalculation materializes any unreported balance currency
            // in a stable sequence; the account balance map preserves insertion order.
            let instruments: BTreeSet<_> = cache
                .iter_client_order_ids_open(None, None, None, None)
                .filter_map(|client_order_id| cache.order(&client_order_id))
                .map(|order| order.instrument_id())
                .collect();

            for instrument_id in instruments {
                let Some(instrument) = cache.instrument(&instrument_id) else {
                    log::error!(
                        "Cannot update initial (order) margin: no instrument found for {instrument_id}"
                    );
                    self.inner.borrow_mut().pending_calcs.insert(instrument_id);
                    initialized = false;
                    continue;
                };

                let orders = cache
                    .orders_open(None, Some(&instrument_id), None, None, None)
                    .into_iter()
                    .map(|order| order.clone())
                    .collect::<Vec<OrderAny>>();
                instruments_with_orders.push((instrument.clone(), orders));
            }
            instruments_with_orders
        };

        for (instrument, orders_open) in &orders_and_instruments {
            let mut by_account: IndexMap<Option<AccountId>, Vec<&OrderAny>> = IndexMap::new();
            for order in orders_open {
                by_account
                    .entry(order.account_id())
                    .or_default()
                    .push(order);
            }

            for (account_id, orders) in by_account {
                let account = {
                    let cache = self.cache.borrow();

                    match resolve_account_for_instrument(
                        &cache,
                        &instrument.id(),
                        account_id.as_ref(),
                    ) {
                        Some(account)
                            if matches!(&*account, AccountAny::Cash(_) | AccountAny::Margin(_))
                                && !account.calculated_account_state() =>
                        {
                            continue;
                        }
                        Some(account) => account.cloned(),
                        None => {
                            log::error!(
                                "Cannot update initial (order) margin: no account registered for {}",
                                instrument.id().venue
                            );
                            self.inner
                                .borrow_mut()
                                .pending_calcs
                                .insert(instrument.id());
                            initialized = false;
                            continue;
                        }
                    }
                };

                let result = self.inner.borrow_mut().accounts.update_orders(
                    &account,
                    instrument,
                    &orders,
                    self.clock.borrow().timestamp_ns(),
                );

                match result {
                    Some((updated_account, _)) => {
                        self.cache
                            .borrow_mut()
                            .update_account(&updated_account)
                            .unwrap();
                    }
                    None => {
                        self.inner
                            .borrow_mut()
                            .pending_calcs
                            .insert(instrument.id());
                        initialized = false;
                    }
                }
            }
        }

        let total_orders = orders_and_instruments
            .into_iter()
            .map(|(_, orders)| orders.len())
            .sum::<usize>();

        log::info!(
            color = if total_orders > 0 { LogColor::Blue as u8 } else { LogColor::Normal as u8 };
            "Initialized {} open order{}",
            total_orders,
            if total_orders == 1 { "" } else { "s" }
        );

        self.inner.borrow_mut().initialized = initialized;
    }

    /// Rebuilds Wallet account reservations from locally active orders.
    ///
    /// This runs independently of venue reconciliation because Wallet reservations are transient
    /// and must be reconstructed after every cache restore.
    ///
    /// # Errors
    ///
    /// Returns an error if an active Wallet order cannot be resolved to an instrument or its debit
    /// reservation cannot be reconstructed exactly.
    pub fn initialize_wallet_orders(&mut self) -> anyhow::Result<()> {
        let grouped_orders = {
            let cache = self.cache.borrow();
            let mut client_order_ids = BTreeSet::new();
            client_order_ids.extend(cache.iter_client_order_ids_open(None, None, None, None));
            client_order_ids.extend(cache.iter_client_order_ids_inflight(None, None, None, None));

            let mut grouped: IndexMap<(AccountId, InstrumentId), Vec<OrderAny>> = IndexMap::new();

            for client_order_id in client_order_ids {
                let Some(order) = cache.order(&client_order_id) else {
                    continue;
                };

                if !wallet_order_reserves_balance(&order) {
                    continue;
                }

                let Some(account) = resolve_account_for_instrument(
                    &cache,
                    &order.instrument_id(),
                    order.account_id().as_ref(),
                ) else {
                    continue;
                };

                if !matches!(&*account, AccountAny::Wallet(_)) {
                    continue;
                }

                if cache.instrument(&order.instrument_id()).is_none() {
                    anyhow::bail!(
                        "cannot rebuild Wallet reservations: no instrument found for {}",
                        order.instrument_id()
                    );
                }

                grouped
                    .entry((account.id(), order.instrument_id()))
                    .or_default()
                    .push((*order).clone());
            }
            grouped
        };

        let total_orders = grouped_orders.values().map(Vec::len).sum::<usize>();
        for ((account_id, instrument_id), orders) in grouped_orders {
            let (account, instrument) = {
                let cache = self.cache.borrow();
                let account = cache.account_owned(&account_id).ok_or_else(|| {
                    anyhow::anyhow!(
                        "cannot rebuild Wallet reservations: account {account_id} not found"
                    )
                })?;
                let instrument = cache.instrument(&instrument_id).cloned().ok_or_else(|| {
                    anyhow::anyhow!(
                        "cannot rebuild Wallet reservations: instrument {instrument_id} not found"
                    )
                })?;
                (account, instrument)
            };
            let order_refs = orders.iter().collect::<Vec<_>>();
            let Some((updated_account, _)) = self.inner.borrow().accounts.update_orders(
                &account,
                &instrument,
                &order_refs,
                self.clock.borrow().timestamp_ns(),
            ) else {
                anyhow::bail!(
                    "cannot rebuild Wallet reservations for account {account_id} and instrument {instrument_id}"
                );
            };
            self.cache.borrow_mut().update_account(&updated_account)?;
        }

        log::info!(
            color = if total_orders > 0 { LogColor::Blue as u8 } else { LogColor::Normal as u8 };
            "Initialized {} Wallet reservation{}",
            total_orders,
            if total_orders == 1 { "" } else { "s" }
        );
        Ok(())
    }

    /// Initializes net positions, PnL, and calculated position margin.
    ///
    /// Margin accounts with `calculate_account_state` disabled retain reported balances and margins.
    ///
    /// # Panics
    ///
    /// Panics if calculation of PnL or updating the cache with a mutated account fails.
    pub fn initialize_positions(&mut self) {
        self.inner.borrow_mut().unrealized_pnls.clear();
        let all_positions_open: Vec<Position>;

        // Ordered for the same reason as `initialize_orders`
        let mut instruments = BTreeSet::new();
        {
            let cache = self.cache.borrow();
            all_positions_open = cache
                .positions_open(None, None, None, None, None)
                .into_iter()
                .map(|p| p.cloned())
                .collect();

            for position in &all_positions_open {
                instruments.insert(position.instrument_id);
            }
        }

        let mut initialized = self.orders_initialized();

        for instrument_id in instruments {
            let positions_open: Vec<Position> = {
                let cache = self.cache.borrow();
                cache
                    .positions_open(None, Some(&instrument_id), None, None, None)
                    .into_iter()
                    .map(|p| p.cloned())
                    .collect()
            };

            let position_refs: Vec<&Position> = positions_open.iter().collect();
            self.update_net_position(&instrument_id, &position_refs);

            if let Some(calculated_unrealized_pnl) =
                self.calculate_unrealized_pnl(&instrument_id, None, None, None)
            {
                self.inner
                    .borrow_mut()
                    .unrealized_pnls
                    .insert(instrument_id, calculated_unrealized_pnl);
            } else {
                log::debug!(
                    "Failed to calculate unrealized PnL for {instrument_id}, marking as pending"
                );
                self.inner.borrow_mut().pending_calcs.insert(instrument_id);
                initialized = false;
            }

            if self
                .calculate_realized_pnl(&instrument_id, None, None)
                .is_none()
            {
                log::warn!(
                    "Failed to calculate realized PnL for {instrument_id}, marking as pending"
                );
                self.inner.borrow_mut().pending_calcs.insert(instrument_id);
                initialized = false;
            }

            let instrument = {
                let cache = self.cache.borrow();
                let Some(instrument) = cache.instrument(&instrument_id).cloned() else {
                    log::error!(
                        "Cannot update maintenance (position) margin: no instrument found for {instrument_id}"
                    );
                    initialized = false;
                    break;
                };
                instrument
            };

            initialized &= self.initialize_position_margins(&instrument, &positions_open);
        }

        let open_count = all_positions_open.len();
        self.inner.borrow_mut().initialized = initialized;
        log::info!(
            color = if open_count > 0 { LogColor::Blue as u8 } else { LogColor::Normal as u8 };
            "Initialized {} open position{}",
            open_count,
            if open_count == 1 { "" } else { "s" }
        );

        if self.config.snapshot_interval_ms.is_some() {
            let account_ids: AHashSet<AccountId> =
                all_positions_open.iter().map(|p| p.account_id).collect();

            for account_id in account_ids {
                update_snapshot_timer_state(
                    &self.cache,
                    &self.clock,
                    &self.inner,
                    self.config,
                    account_id,
                );
            }
        }
    }

    fn initialize_position_margins(
        &self,
        instrument: &InstrumentAny,
        positions_open: &[Position],
    ) -> bool {
        let mut initialized = true;
        let mut by_account: IndexMap<AccountId, Vec<&Position>> = IndexMap::new();
        for position in positions_open {
            by_account
                .entry(position.account_id)
                .or_default()
                .push(position);
        }

        for (account_id, positions) in by_account {
            let account = {
                let cache = self.cache.borrow();

                let Some(account) = cache.account(&account_id).map(|a| a.cloned()) else {
                    log::error!(
                        "Cannot update maintenance (position) margin: no account registered for {account_id}"
                    );
                    initialized = false;
                    continue;
                };

                account
            };

            let AccountAny::Margin(margin_account) = account else {
                continue;
            };

            if !margin_account.calculate_account_state {
                continue;
            }

            let result = self.inner.borrow_mut().accounts.update_positions(
                &margin_account,
                instrument,
                positions,
                self.clock.borrow().timestamp_ns(),
            );

            match result {
                Some((updated_account, _)) => {
                    self.cache
                        .borrow_mut()
                        .update_account(&AccountAny::Margin(updated_account))
                        .unwrap();
                }
                None => initialized = false,
            }
        }

        initialized
    }

    fn orders_initialized(&self) -> bool {
        let inner = self.inner.borrow();
        if inner.initialized {
            return true;
        }

        let cache = self.cache.borrow();
        cache
            .iter_client_order_ids_open(None, None, None, None)
            .filter_map(|client_order_id| cache.order(&client_order_id))
            .all(|order| !inner.pending_calcs.contains(&order.instrument_id()))
    }

    /// Updates portfolio calculations based on a new quote tick.
    ///
    /// Recalculates unrealized PnL for positions affected by the quote update.
    pub fn update_quote_tick(&mut self, quote: &QuoteTick) {
        update_quote_tick(&self.cache, &self.clock, &self.inner, self.config, quote);
    }

    /// Updates portfolio calculations based on a new bar.
    ///
    /// Updates cached bar close prices and recalculates unrealized PnL.
    pub fn update_bar(&mut self, bar: &Bar) {
        update_bar(&self.cache, &self.clock, &self.inner, self.config, bar);
    }

    /// Updates portfolio with a new account state event.
    pub fn update_account(&mut self, event: &AccountState) {
        update_account(&self.clock, &self.cache, &self.inner, self.config, event);
    }

    /// Updates portfolio calculations based on an order event.
    ///
    /// Handles balance updates for order fills and margin calculations for order changes.
    /// Fill voids also revise recorded trade closes.
    pub fn update_order(&mut self, event: &OrderEventAny) {
        update_order(
            &self.cache,
            &self.clock,
            &self.inner,
            self.config,
            event,
            OrderUpdateSource::Topic,
        );
    }

    /// Returns realized PnLs recorded during portfolio event processing.
    ///
    /// Each record is `(position_id, ts_event, realized_pnl)`, in ascending timestamp order.
    /// Fill voids discard prior records for revised or removed closes.
    /// Unaffected closes retain their close-time
    /// base-currency conversion. Rebuilt closes that need a new conversion use the rate
    /// available during correction.
    #[must_use]
    pub fn recorded_realized_pnls(&self) -> AHashMap<Currency, Vec<(PositionId, UnixNanos, f64)>> {
        self.inner.borrow().recorded_realized_pnls()
    }

    /// Computes an owned [`PortfolioStatistics`] snapshot from the portfolio's current cache state.
    ///
    /// Aggregates balances across every account, includes cached positions and their snapshots, and
    /// merges close-time PnLs recorded during processing. Recomputes on each call; callers on hot paths
    /// should invoke it sparingly.
    ///
    /// Logs and omits PnL statistics for currencies with unrepresentable balance totals.
    /// Also logs and omits PnL statistics and equity series that need unsupported float precision.
    /// Use [`Self::try_analyzer`] to receive an error.
    #[must_use]
    pub fn statistics(&self) -> PortfolioStatistics {
        self.analyzer().statistics()
    }

    /// Builds a [`PortfolioAnalyzer`] populated from the portfolio's current cache state.
    ///
    /// Aggregates balances across every account, includes cached positions and their snapshots,
    /// merges close-time PnLs recorded during processing, and carries the registered statistics
    /// so custom registrations participate. Every analysis path builds its analyzer here, so a
    /// new caller cannot omit the registrations. Recomputes on each call; callers on hot paths
    /// should invoke it sparingly.
    ///
    /// Aggregates balances and handles unsupported inputs as described in
    /// [`PortfolioAnalyzer::from_accounts_with_snapshots`]. Use [`Self::try_analyzer`] to receive an error.
    #[must_use]
    pub fn analyzer(&self) -> PortfolioAnalyzer {
        self.build_analyzer(|accounts, positions, history, snapshots, pnls| {
            Ok::<_, Infallible>(PortfolioAnalyzer::from_accounts_with_snapshots(
                accounts, positions, history, snapshots, pnls,
            ))
        })
        .unwrap_or_else(|never| match never {})
    }

    /// Builds an analyzer from the current accounts, positions, and portfolio snapshots.
    ///
    /// # Errors
    ///
    /// Returns an error if [`PortfolioAnalyzer::try_from_accounts_with_snapshots`] fails.
    pub fn try_analyzer(&self) -> anyhow::Result<PortfolioAnalyzer> {
        let analyzer = self.build_analyzer(|accounts, positions, history, snapshots, pnls| {
            PortfolioAnalyzer::try_from_accounts_with_snapshots(
                accounts, positions, history, snapshots, pnls,
            )
        })?;

        Ok(analyzer)
    }

    fn build_analyzer<E>(
        &self,
        build: impl FnOnce(
            &[AccountAny],
            &[Position],
            &[Position],
            Vec<&PortfolioSnapshot>,
            AHashMap<Currency, Vec<(PositionId, UnixNanos, f64)>>,
        ) -> Result<PortfolioAnalyzer, E>,
    ) -> Result<PortfolioAnalyzer, E> {
        let cache = self.cache.borrow();
        let accounts = cache.accounts_all_owned();
        let positions: Vec<Position> = cache
            .positions(None, None, None, None, None)
            .into_iter()
            .map(|p| p.cloned())
            .collect();
        let inner = self.inner.borrow();
        let mut snapshots = Vec::new();
        let mut trades = PortfolioAnalyzer::new();

        // Seed the native series in ledger order so matches consume these rows before unrecorded ties.
        for (cycle, close) in &inner.recorded_closes {
            trades.add_trade(&cycle.position_id, close.ts_event, &close.pnl);
        }

        for position in &positions {
            let cycle = position
                .is_closed()
                .then(|| ClosedPositionCycle::new(position.id, position));
            inner.add_unrecorded_trade(&mut trades, position, cycle);
        }

        for position in &positions {
            snapshots.extend(collect_trade_snapshots(
                &cache,
                &inner,
                position,
                &mut trades,
            ));
        }

        let recorded = inner.recorded_realized_pnls();
        let portfolio_snapshots = inner
            .portfolio_snapshots
            .values()
            .flat_map(|ring| ring.iter())
            .collect::<Vec<_>>();
        let mut analyzer = build(
            &accounts,
            &positions,
            &snapshots,
            portfolio_snapshots,
            recorded,
        )?;
        analyzer.realized_pnls = trades.realized_pnls;
        analyzer.replace_statistics(inner.analyzer.statistics.clone());
        Ok(analyzer)
    }

    /// Returns the statistics registered for portfolio and backtest analysis.
    ///
    /// The set contains the built-in defaults plus any statistic registered through
    /// [`Self::register_statistic`], minus any deregistered.
    #[must_use]
    pub fn registered_statistics(&self) -> AHashMap<String, Statistic> {
        self.inner.borrow().analyzer.statistics.clone()
    }

    /// Registers `statistic` for inclusion in portfolio and backtest analysis.
    ///
    /// The registration persists across [`Self::statistics`] calls and analyzer state resets.
    /// Registering a statistic whose name matches an existing one replaces it.
    pub fn register_statistic(&mut self, statistic: Statistic) {
        self.inner
            .borrow_mut()
            .analyzer
            .register_statistic(statistic);
    }

    /// Removes the statistic matching `statistic` by name from analysis.
    pub fn deregister_statistic(&mut self, statistic: &Statistic) {
        self.inner
            .borrow_mut()
            .analyzer
            .deregister_statistic(statistic);
    }

    /// Removes all registered statistics, including the built-in defaults.
    pub fn deregister_statistics(&mut self) {
        self.inner.borrow_mut().analyzer.deregister_statistics();
    }

    /// Updates portfolio calculations based on a position event.
    ///
    /// Recalculates net positions, unrealized PnL, and margin requirements.
    pub fn update_position(&mut self, event: &PositionEvent) {
        update_position(&self.cache, &self.clock, &self.inner, self.config, event);
    }

    fn update_net_position(&self, instrument_id: &InstrumentId, positions: &[&Position]) {
        let mut net_position = Decimal::ZERO;

        for open_position in positions {
            log::debug!("open_position: {}", *open_position);
            net_position += open_position.signed_decimal_qty();
        }

        let existing_position = self.net_position(instrument_id);
        if existing_position != net_position {
            self.inner
                .borrow_mut()
                .net_positions
                .insert(*instrument_id, net_position);
            log::info!("{instrument_id} net_position={net_position}");
        }
    }

    fn aggregate_unrealized_pnl_by_account(
        &self,
        instrument_id: &InstrumentId,
        price: Option<Price>,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Result<Money, UnrealizedPnlError> {
        let pnls =
            self.unrealized_pnls_by_account(instrument_id, price, account_id, target_currency)?;
        let mut total: Option<Money> = None;
        for pnl in pnls {
            total = Some(match total {
                Some(total) => checked_add_money(total, pnl, "PnL aggregation")
                    .ok_or(UnrealizedPnlError::Invalid)?,
                None => pnl,
            });
        }

        total.ok_or(UnrealizedPnlError::Invalid)
    }

    fn unrealized_pnls_by_account(
        &self,
        instrument_id: &InstrumentId,
        price: Option<Price>,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Result<Vec<Money>, UnrealizedPnlError> {
        let mut account_ids = if let Some(account_id) = account_id {
            vec![*account_id]
        } else {
            let cache = self.cache.borrow();
            cache
                .positions_open(None, Some(instrument_id), None, None, None)
                .iter()
                .map(|position| position.account_id)
                .collect::<Vec<_>>()
        };

        account_ids.sort();
        account_ids.dedup();
        if account_ids.is_empty() {
            let cache = self.cache.borrow();
            let account_id = if let Some(account_id) = account_id {
                cache.account(account_id).map(|account| account.id())
            } else {
                cache
                    .account_for_venue(&instrument_id.venue)
                    .map(|account| account.id())
            }
            .ok_or(UnrealizedPnlError::Invalid)?;
            account_ids.push(account_id);
        }

        let mut pnls = Vec::with_capacity(account_ids.len());
        for account_id in account_ids {
            let pnl = self.calculate_unrealized_pnl_result(
                instrument_id,
                price,
                Some(&account_id),
                target_currency,
            )?;
            pnls.push(pnl);
        }

        Ok(pnls)
    }

    fn aggregate_realized_pnl_by_account(
        &self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<Money> {
        let pnls = self.realized_pnls_by_account(instrument_id, account_id, target_currency)?;
        let mut total: Option<Money> = None;
        for pnl in pnls {
            total = Some(match total {
                Some(total) => checked_add_money(total, pnl, "PnL aggregation")?,
                None => pnl,
            });
        }

        total
    }

    fn realized_pnls_by_account(
        &self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<Vec<Money>> {
        let mut account_ids = if let Some(account_id) = account_id {
            vec![*account_id]
        } else {
            let cache = self.cache.borrow();
            cache
                .positions(None, Some(instrument_id), None, None, None)
                .iter()
                .map(|position| position.account_id)
                .collect::<Vec<_>>()
        };

        if account_id.is_none() {
            let inner = self.inner.borrow();
            account_ids.extend(
                self.cache
                    .borrow()
                    .position_snapshot_ids(instrument_id)
                    .iter()
                    .filter_map(|position_id| inner.snapshot_account_ids.get(position_id))
                    .copied(),
            );
        }

        account_ids.sort();
        account_ids.dedup();
        if account_ids.is_empty() {
            let cache = self.cache.borrow();
            let account_id = if let Some(account_id) = account_id {
                cache.account(account_id).map(|account| account.id())
            } else {
                cache
                    .account_for_venue(&instrument_id.venue)
                    .map(|account| account.id())
            }?;
            account_ids.push(account_id);
        }

        let mut pnls = Vec::with_capacity(account_ids.len());
        for account_id in account_ids {
            let pnl =
                self.calculate_realized_pnl(instrument_id, Some(&account_id), target_currency)?;
            pnls.push(pnl);
        }

        Some(pnls)
    }

    fn calculate_unrealized_pnl(
        &self,
        instrument_id: &InstrumentId,
        price: Option<Price>,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<Money> {
        self.calculate_unrealized_pnl_result(instrument_id, price, account_id, target_currency)
            .ok()
    }

    fn calculate_unrealized_pnl_result(
        &self,
        instrument_id: &InstrumentId,
        price: Option<Price>,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Result<Money, UnrealizedPnlError> {
        let cache = self.cache.borrow();
        let account = resolve_account_for_instrument(&cache, instrument_id, account_id);
        let account = if let Some(account) = account {
            account
        } else {
            log::error!(
                "Cannot calculate unrealized PnL: no account for {} / {account_id:?}",
                instrument_id.venue,
            );
            return Err(UnrealizedPnlError::Invalid);
        };

        let conversion_currency =
            target_currency.or_else(|| self.conversion_base_currency(&account));
        let allow_stale_xrate = target_currency.is_none();
        let mut output_currency = conversion_currency;

        let positions_open =
            cache.positions_open(None, Some(instrument_id), None, account_id, None);

        if positions_open.is_empty()
            && let Some(currency) = cache
                .instrument(instrument_id)
                .map(Instrument::cost_currency)
                .or_else(|| {
                    cache
                        .positions(None, Some(instrument_id), None, account_id, None)
                        .first()
                        .map(|position| position.settlement_currency)
                })
        {
            return Ok(Money::zero(output_currency.unwrap_or(currency)));
        }

        let Some(instrument) = cache.instrument(instrument_id) else {
            log::error!("Cannot calculate unrealized PnL: no instrument for {instrument_id}");
            return Err(UnrealizedPnlError::Invalid);
        };

        let mut total_pnl = Decimal::ZERO;
        // Market data stays immutably borrowed, so each side needs only one price lookup
        let prices = [OnceCell::new(), OnceCell::new()];

        for position in positions_open {
            if position.instrument_id != *instrument_id {
                continue; // Nothing to calculate
            }

            if position.side == PositionSide::Flat {
                continue; // Nothing to calculate
            }

            let price = if let Some(price) = price.or_else(|| {
                *prices[usize::from(position.side == PositionSide::Short)]
                    .get_or_init(|| self.get_price(&position))
            }) {
                price
            } else {
                log::debug!("Cannot calculate unrealized PnL: no prices for {instrument_id}");
                self.inner.borrow_mut().pending_calcs.insert(*instrument_id);
                return Err(UnrealizedPnlError::MissingInput);
            };

            let position_pnl = match position.try_unrealized_pnl(price) {
                Ok(pnl) => pnl,
                Err(e) => {
                    log::error!(
                        "Cannot calculate unrealized PnL for {}: {e}",
                        position.instrument_id
                    );
                    self.inner.borrow_mut().pending_calcs.insert(*instrument_id);
                    return Err(UnrealizedPnlError::Invalid);
                }
            };
            let source_currency = position_pnl.currency;
            let currency = conversion_currency.unwrap_or(source_currency);
            match output_currency {
                None => output_currency = Some(currency),
                Some(first) if first != currency => {
                    log::error!(
                        "Cannot calculate unrealized PnL: positions have different output \
                        currencies ({first} vs {currency})"
                    );
                    return Err(UnrealizedPnlError::Invalid);
                }
                _ => {}
            }

            let mut pnl = position_pnl.as_decimal();

            if let Some(conversion_currency) = conversion_currency {
                let xrate = if let Some(xrate) = self.calculate_xrate(
                    instrument.id().venue,
                    source_currency,
                    conversion_currency,
                    allow_stale_xrate,
                ) {
                    xrate
                } else {
                    log::warn!(
                        "Cannot calculate unrealized PnL for {instrument_id}: missing exchange rate \
                        for {source_currency}/{conversion_currency}"
                    );
                    self.inner.borrow_mut().pending_calcs.insert(*instrument_id);
                    return Err(UnrealizedPnlError::MissingInput);
                };

                let Some(converted) = pnl.checked_mul(xrate) else {
                    log::error!("Cannot calculate unrealized PnL: currency conversion overflow");
                    self.inner.borrow_mut().pending_calcs.insert(*instrument_id);
                    return Err(UnrealizedPnlError::Invalid);
                };
                pnl = converted.round_dp(u32::from(currency.precision));
            }

            let Some(updated_total) = total_pnl.checked_add(pnl) else {
                log::error!("Cannot calculate unrealized PnL: total overflow");
                self.inner.borrow_mut().pending_calcs.insert(*instrument_id);
                return Err(UnrealizedPnlError::Invalid);
            };
            total_pnl = updated_total;
        }

        let currency = output_currency.unwrap_or_else(|| instrument.cost_currency());
        match Money::from_decimal(total_pnl, currency) {
            Ok(money) => Ok(money),
            Err(e) => {
                log::error!("Cannot calculate unrealized PnL: {e}");
                Err(UnrealizedPnlError::Invalid)
            }
        }
    }

    fn ensure_snapshot_pnls_cached_for(&self, instrument_id: &InstrumentId) {
        // Performance: This method maintains an incremental cache of snapshot PnLs
        // It only deserializes new snapshots that haven't been processed yet
        // Tracks sum and last PnL per position for efficient NETTING OMS support

        // Get all position IDs that have snapshots for this instrument
        let snapshot_position_ids = self.cache.borrow().position_snapshot_ids(instrument_id);

        if snapshot_position_ids.is_empty() {
            return; // Nothing to process
        }

        let mut rebuild = false;

        // Detect purge/reset (count regression) or a settle that replaced frames without moving
        // the count, both of which invalidate the cached per-position aggregates
        for position_id in &snapshot_position_ids {
            let curr_count = self.cache.borrow().position_snapshot_count(position_id);
            let curr_revision = self.cache.borrow().position_snapshot_revision(position_id);
            let prev_count = self
                .inner
                .borrow()
                .snapshot_processed_counts
                .get(position_id)
                .copied()
                .unwrap_or(0);
            let prev_revision = self
                .inner
                .borrow()
                .snapshot_processed_revisions
                .get(position_id)
                .copied()
                .unwrap_or(0);

            if prev_count > curr_count || prev_revision != curr_revision {
                rebuild = true;
                break;
            }
        }

        if rebuild {
            // Full rebuild: process all snapshots from scratch
            for position_id in &snapshot_position_ids {
                // Track the raw frame count, not the decoded count: snapshots that fail
                // to deserialize are skipped and would otherwise make the incremental
                // path reprocess trailing valid frames next time.
                let snapshot_count = self.cache.borrow().position_snapshot_count(position_id);
                let snapshot_revision = self.cache.borrow().position_snapshot_revision(position_id);
                let snapshots = self
                    .cache
                    .borrow()
                    .position_snapshots(Some(position_id), None);

                let mut sum_pnl: Option<Money> = None;
                let mut last_frame: Option<(&Position, Money)> = None;
                let mut snapshot_account_id: Option<AccountId> = None;
                let mut currency_mismatch = false;
                let mut aggregation_overflow = false;

                for snapshot in &snapshots {
                    snapshot_account_id.get_or_insert(snapshot.account_id);
                    if let Some(realized_pnl) = snapshot.realized_pnl {
                        if let Some(sum) = sum_pnl {
                            if sum.currency == realized_pnl.currency {
                                if let Some(updated) = sum.checked_add(realized_pnl) {
                                    sum_pnl = Some(updated);
                                } else {
                                    aggregation_overflow = true;
                                }
                            } else {
                                currency_mismatch = true;
                            }
                        } else {
                            sum_pnl = Some(realized_pnl);
                        }

                        last_frame = Some((snapshot, realized_pnl));
                    }
                }

                let mut inner = self.inner.borrow_mut();

                if !aggregation_overflow && let Some(sum) = sum_pnl {
                    inner.snapshot_sum_per_position.insert(*position_id, sum);
                    if let Some((snapshot, last_pnl)) = last_frame {
                        inner
                            .snapshot_last_per_position
                            .insert(*position_id, LastSnapshotFrame::new(snapshot, last_pnl));
                    }
                } else {
                    inner.snapshot_sum_per_position.remove(position_id);
                    inner.snapshot_last_per_position.remove(position_id);
                }

                if currency_mismatch {
                    inner.snapshot_currency_mismatches.insert(*position_id);
                } else {
                    inner.snapshot_currency_mismatches.remove(position_id);
                }

                if aggregation_overflow {
                    inner.snapshot_aggregation_overflows.insert(*position_id);
                } else {
                    inner.snapshot_aggregation_overflows.remove(position_id);
                }

                if let Some(account_id) = snapshot_account_id {
                    inner.snapshot_account_ids.insert(*position_id, account_id);
                } else {
                    inner.snapshot_account_ids.remove(position_id);
                }

                inner
                    .snapshot_processed_counts
                    .insert(*position_id, snapshot_count);
                inner
                    .snapshot_processed_revisions
                    .insert(*position_id, snapshot_revision);
            }
        } else {
            // Incremental path: only process new snapshots
            for position_id in &snapshot_position_ids {
                // Compare raw frame counts first so untouched positions skip any
                // allocation/serde cost on repeated PnL refreshes.
                let curr_count = self.cache.borrow().position_snapshot_count(position_id);
                let curr_revision = self.cache.borrow().position_snapshot_revision(position_id);
                let prev_count = self
                    .inner
                    .borrow()
                    .snapshot_processed_counts
                    .get(position_id)
                    .copied()
                    .unwrap_or(0);

                if prev_count >= curr_count {
                    continue;
                }

                let mut sum_pnl = self
                    .inner
                    .borrow()
                    .snapshot_sum_per_position
                    .get(position_id)
                    .copied();
                let mut last_frame: Option<(&Position, Money)> = None;
                let mut snapshot_account_id: Option<AccountId> = None;
                let mut currency_mismatch = self
                    .inner
                    .borrow()
                    .snapshot_currency_mismatches
                    .contains(position_id);
                let mut aggregation_overflow = self
                    .inner
                    .borrow()
                    .snapshot_aggregation_overflows
                    .contains(position_id);

                let new_snapshots = self
                    .cache
                    .borrow()
                    .position_snapshots_from(position_id, prev_count);

                for snapshot in &new_snapshots {
                    snapshot_account_id.get_or_insert(snapshot.account_id);
                    if let Some(realized_pnl) = snapshot.realized_pnl {
                        if let Some(sum) = sum_pnl {
                            if sum.currency == realized_pnl.currency {
                                if let Some(updated) = sum.checked_add(realized_pnl) {
                                    sum_pnl = Some(updated);
                                } else {
                                    aggregation_overflow = true;
                                }
                            } else {
                                currency_mismatch = true;
                            }
                        } else {
                            sum_pnl = Some(realized_pnl);
                        }

                        last_frame = Some((snapshot, realized_pnl));
                    }
                }

                let mut inner = self.inner.borrow_mut();

                if !aggregation_overflow && let Some(sum) = sum_pnl {
                    inner.snapshot_sum_per_position.insert(*position_id, sum);
                    if let Some((snapshot, last_pnl)) = last_frame {
                        inner
                            .snapshot_last_per_position
                            .insert(*position_id, LastSnapshotFrame::new(snapshot, last_pnl));
                    }
                }

                if currency_mismatch {
                    inner.snapshot_currency_mismatches.insert(*position_id);
                }

                if aggregation_overflow {
                    inner.snapshot_aggregation_overflows.insert(*position_id);
                    inner.snapshot_sum_per_position.remove(position_id);
                    inner.snapshot_last_per_position.remove(position_id);
                }

                if let Some(account_id) = snapshot_account_id
                    && !inner.snapshot_account_ids.contains_key(position_id)
                {
                    inner.snapshot_account_ids.insert(*position_id, account_id);
                }

                inner
                    .snapshot_processed_counts
                    .insert(*position_id, curr_count);
                inner
                    .snapshot_processed_revisions
                    .insert(*position_id, curr_revision);
            }
        }
    }

    fn calculate_realized_pnl(
        &self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
        target_currency: Option<Currency>,
    ) -> Option<Money> {
        // Ensure snapshot PnLs are cached for this instrument
        self.ensure_snapshot_pnls_cached_for(instrument_id);

        let cache = self.cache.borrow();
        let account = resolve_account_for_instrument(&cache, instrument_id, account_id);
        let account = if let Some(account) = account {
            account
        } else {
            log::error!(
                "Cannot calculate realized PnL: no account for {} / {account_id:?}",
                instrument_id.venue,
            );
            return None;
        };

        let instrument = cache.instrument(instrument_id);
        let positions = cache.positions(None, Some(instrument_id), None, account_id, None);

        // Filter snapshots by account when requested so closed-position PnL
        // from other accounts on the same venue does not leak in. Sort the
        // collected IDs so the per-snapshot pending-calcs/early-return path
        // and the value accumulation iterate in a deterministic sequence.
        let mut snapshot_position_ids: Vec<PositionId> = if let Some(filter_id) = account_id {
            let inner = self.inner.borrow();
            cache
                .position_snapshot_ids(instrument_id)
                .into_iter()
                .filter(|pid| {
                    inner
                        .snapshot_account_ids
                        .get(pid)
                        .is_some_and(|id| id == filter_id)
                })
                .collect()
        } else {
            cache
                .position_snapshot_ids(instrument_id)
                .into_iter()
                .collect()
        };
        snapshot_position_ids.sort();

        if snapshot_position_ids.iter().any(|position_id| {
            self.inner
                .borrow()
                .snapshot_currency_mismatches
                .contains(position_id)
        }) {
            log::error!(
                "Cannot calculate realized PnL: snapshots for {instrument_id} contain mixed \
                cost currencies"
            );
            return None;
        }

        if snapshot_position_ids.iter().any(|position_id| {
            self.inner
                .borrow()
                .snapshot_aggregation_overflows
                .contains(position_id)
        }) {
            log::error!(
                "Cannot calculate realized PnL: snapshot aggregation for {instrument_id} exceeds Money bounds"
            );
            return None;
        }

        let conversion_currency =
            target_currency.or_else(|| self.conversion_base_currency(&account));
        let allow_stale_xrate = target_currency.is_none();

        // Recorded PnL retains its currency after the instrument definition is purged
        let currency = positions
            .first()
            .map(|position| position.settlement_currency)
            .or_else(|| {
                let inner = self.inner.borrow();
                snapshot_position_ids.iter().find_map(|position_id| {
                    inner
                        .snapshot_sum_per_position
                        .get(position_id)
                        .map(|pnl| pnl.currency)
                })
            })
            .or_else(|| instrument.map(Instrument::cost_currency))
            .or_else(|| {
                log::error!("Cannot calculate realized PnL: no instrument for {instrument_id}");
                None
            })?;
        let currency = conversion_currency.unwrap_or(currency);

        let mut total_pnl = Decimal::ZERO;

        for position_id in &snapshot_position_ids {
            let Some(mut sum_pnl) = self
                .inner
                .borrow()
                .snapshot_sum_per_position
                .get(position_id)
                .copied()
            else {
                continue;
            };

            // A closed position whose final cycle was snapshotted carries that cycle both in
            // its last frame and in its own realized PnL, which the loop below adds; drop
            // the frame here so the cycle lands once, matching fills as well as PnL since an
            // earlier cycle can realize the same amount.
            let position = positions.iter().find(|p| p.id == *position_id);

            let last_pnl = position.and_then(|position| {
                self.inner
                    .borrow()
                    .snapshot_last_per_position
                    .get(position_id)
                    .filter(|last| last.duplicates_closed_cycle(position))
                    .map(|last| last.realized_pnl)
            });

            if let Some(last_pnl) = last_pnl {
                sum_pnl = match sum_pnl.checked_sub(last_pnl) {
                    Some(remaining) => remaining,
                    None => {
                        log::error!(
                            "Cannot calculate realized PnL: snapshot adjustment exceeds Money bounds"
                        );
                        return None;
                    }
                };
            }

            if !pnl_currency_is_compatible(conversion_currency, currency, sum_pnl.currency) {
                return None;
            }

            let pnl = if let Some(conversion_currency) = conversion_currency {
                self.checked_convert_realized_pnl(
                    sum_pnl,
                    conversion_currency,
                    *instrument_id,
                    allow_stale_xrate,
                )?
            } else {
                sum_pnl.as_decimal()
            };

            total_pnl = self.checked_add_realized_pnl(total_pnl, pnl, *instrument_id)?;
        }

        // Add realized PnL from current active positions
        for position in positions {
            if position.instrument_id != *instrument_id {
                continue;
            }

            let Some(realized_pnl) = position.realized_pnl else {
                continue;
            };

            if !pnl_currency_is_compatible(conversion_currency, currency, realized_pnl.currency) {
                return None;
            }

            let pnl = if let Some(conversion_currency) = conversion_currency {
                self.checked_convert_realized_pnl(
                    realized_pnl,
                    conversion_currency,
                    *instrument_id,
                    allow_stale_xrate,
                )?
            } else {
                realized_pnl.as_decimal()
            };

            total_pnl = self.checked_add_realized_pnl(total_pnl, pnl, *instrument_id)?;
        }

        match Money::from_decimal(total_pnl, currency) {
            Ok(money) => Some(money),
            Err(e) => {
                log::error!("Cannot calculate realized PnL: {e}");
                None
            }
        }
    }

    fn checked_convert_realized_pnl(
        &self,
        pnl: Money,
        currency: Currency,
        instrument_id: InstrumentId,
        allow_stale_xrate: bool,
    ) -> Option<Decimal> {
        let xrate = if let Some(xrate) = self.calculate_xrate(
            instrument_id.venue,
            pnl.currency,
            currency,
            allow_stale_xrate,
        ) {
            xrate
        } else {
            log::warn!(
                "Cannot calculate realized PnL: insufficient exchange rate data for {}/{}, marking as pending calculation",
                pnl.currency,
                currency
            );
            self.inner.borrow_mut().pending_calcs.insert(instrument_id);
            return None;
        };

        let Some(converted) = pnl.as_decimal().checked_mul(xrate) else {
            log::error!("Cannot calculate realized PnL: currency conversion overflow");
            self.inner.borrow_mut().pending_calcs.insert(instrument_id);
            return None;
        };
        Some(converted.round_dp(u32::from(currency.precision)))
    }

    fn checked_add_realized_pnl(
        &self,
        total: Decimal,
        pnl: Decimal,
        instrument_id: InstrumentId,
    ) -> Option<Decimal> {
        let Some(total) = total.checked_add(pnl) else {
            log::error!("Cannot calculate realized PnL: total overflow");
            self.inner.borrow_mut().pending_calcs.insert(instrument_id);
            return None;
        };
        Some(total)
    }

    fn get_price(&self, position: &Position) -> Option<Price> {
        self.price_for_side(&position.instrument_id, position.side)
    }

    fn price_for_side(&self, instrument_id: &InstrumentId, side: PositionSide) -> Option<Price> {
        let cache = self.cache.borrow();

        let price_type = match side {
            PositionSide::Long => PriceType::Bid,
            PositionSide::Short => PriceType::Ask,
            PositionSide::Flat => {
                log::error!("Cannot get price for invalid position side {side}");
                return None;
            }
        };

        // A price at or below zero is valid where the instrument allows it
        let allows_non_positive = || {
            cache
                .instrument(instrument_id)
                .is_some_and(Instrument::allows_negative_price)
        };
        let is_valid =
            |price: &Price| !price.is_sentinel() && (price.is_positive() || allows_non_positive());
        let mark_price = if self.config.use_mark_prices {
            cache.mark_price(instrument_id).map(|mark| mark.value)
        } else {
            None
        };
        // An empty quote side can arrive as a zero price with zero size, so a price at or below
        // zero counts only with size behind it
        let quote_price = || {
            cache.quote(instrument_id).and_then(|quote| {
                let (price, size) = match price_type {
                    PriceType::Bid => (quote.bid_price, quote.bid_size),
                    _ => (quote.ask_price, quote.ask_size),
                };
                (is_valid(&price) && (price.as_decimal() > Decimal::ZERO || size.is_positive()))
                    .then_some(price)
            })
        };
        let current = mark_price
            .filter(is_valid)
            .or_else(quote_price)
            .or_else(|| cache.price(instrument_id, PriceType::Last).filter(is_valid))
            .or_else(|| {
                self.inner
                    .borrow()
                    .bar_close_prices
                    .get(instrument_id)
                    .filter(|price| is_valid(price))
                    .copied()
            });
        drop(cache);

        let key = (*instrument_id, side);
        let mut inner = self.inner.borrow_mut();
        if let Some(price) = current {
            inner.last_prices.insert(key, price);
            inner.stale_prices.remove(&key);
            Some(price)
        } else if let Some(price) = inner.last_prices.get(&key).copied() {
            inner.stale_prices.insert(key);
            Some(price)
        } else {
            inner.stale_prices.remove(&key);
            None
        }
    }

    fn calculate_xrate_to_base(
        &self,
        instrument: &InstrumentAny,
        account: &AccountAny,
        source_currency: Currency,
    ) -> Option<Decimal> {
        if !self.config.convert_to_account_base_currency {
            return Some(Decimal::ONE); // No conversion needed
        }

        let base_currency = match account.base_currency() {
            Some(base_currency) => base_currency,
            None => return Some(Decimal::ONE),
        };

        self.calculate_xrate(instrument.id().venue, source_currency, base_currency, true)
    }

    fn calculate_xrate(
        &self,
        venue: Venue,
        source_currency: Currency,
        target_currency: Currency,
        allow_stale: bool,
    ) -> Option<Decimal> {
        if source_currency == target_currency {
            return Some(Decimal::ONE);
        }

        let cache = self.cache.borrow();
        let mark_xrate = if self.config.use_mark_xrates {
            cache
                .get_mark_xrate(source_currency, target_currency)
                .and_then(|xrate| Decimal::try_from(xrate).ok())
        } else {
            None
        };
        let current = mark_xrate
            .filter(|xrate| *xrate > Decimal::ZERO)
            .or_else(|| {
                cache
                    .get_xrate(venue, source_currency, target_currency, PriceType::Mid)
                    .filter(|xrate| *xrate > Decimal::ZERO)
            });
        drop(cache);

        let key = (venue, source_currency, target_currency);
        let mut inner = self.inner.borrow_mut();
        if let Some(xrate) = current {
            inner.last_xrates.insert(key, xrate);
            inner.stale_xrates.remove(&key);
            Some(xrate)
        } else if allow_stale && let Some(xrate) = inner.last_xrates.get(&key).copied() {
            inner.stale_xrates.insert(key);
            Some(xrate)
        } else {
            inner.stale_xrates.remove(&key);
            None
        }
    }

    // Pairs with `calculate_xrate_to_base`, which yields a unit rate when conversion is disabled:
    // the output currency must ignore the account base currency for the same reason, otherwise a
    // native cost-currency amount is labeled with a currency it was never converted into.
    fn conversion_base_currency(&self, account: &AccountAny) -> Option<Currency> {
        if self.config.convert_to_account_base_currency {
            account.base_currency()
        } else {
            None
        }
    }
}

fn checked_add_money(lhs: Money, rhs: Money, context: &str) -> Option<Money> {
    if lhs.currency != rhs.currency {
        log::error!(
            "Cannot calculate {context}: currency mismatch {} vs {}",
            lhs.currency,
            rhs.currency
        );
        return None;
    }

    match lhs.checked_add(rhs) {
        Some(total) => Some(total),
        None => {
            log::error!("Cannot calculate {context}: total exceeds Money bounds");
            None
        }
    }
}

fn checked_add_money_map(
    totals: &mut IndexMap<Currency, Money>,
    money: Money,
    context: &str,
) -> Option<()> {
    let currency = money.currency;
    match totals.get_mut(&currency) {
        Some(total) => *total = checked_add_money(*total, money, context)?,
        None => {
            totals.insert(currency, money);
        }
    }
    Some(())
}

fn checked_add_decimal_map(
    totals: &mut IndexMap<Currency, Decimal>,
    currency: Currency,
    amount: Decimal,
) -> Option<()> {
    let total = totals.entry(currency).or_default();
    *total = total.checked_add(amount).or_else(|| {
        log::error!("Cannot aggregate {currency} values: Decimal overflow");
        None
    })?;

    Some(())
}

fn pnl_currency_is_compatible(
    base_currency: Option<Currency>,
    output_currency: Currency,
    source_currency: Currency,
) -> bool {
    if base_currency.is_none() && source_currency != output_currency {
        log::error!(
            "Cannot calculate realized PnL: records have different cost currencies \
            ({output_currency} vs {source_currency})"
        );
        false
    } else {
        true
    }
}

fn account_reports_cash(account: &AccountAny) -> bool {
    matches!(account, AccountAny::Margin(_))
        && account_reports_marker(account, BALANCES_ARE_CASH_INFO_KEY)
}

fn account_reports_equity(account: &AccountAny) -> bool {
    account_reports_marker(account, BALANCES_ARE_EQUITY_INFO_KEY)
}

// A calculated account updates its balances from fills, so what the venue said of them lapses
fn account_reports_marker(account: &AccountAny, key: &str) -> bool {
    !account.calculated_account_state()
        && account
            .events_ref()
            .last()
            .and_then(|event| event.info.as_ref())
            .and_then(|info| info.get_bool(key))
            == Some(true)
}

// The account of a position on the venue, an open one before a closed one. Among the open ones, an
// account which says what its balances hold goes first, the lowest ID when several do
fn venue_position_account_id(cache: &Cache, venue: Venue) -> Option<AccountId> {
    let open = cache.positions_open(Some(&venue), None, None, None, None);
    open.iter()
        .map(|position| position.account_id)
        .filter(|id| {
            cache.account_ref(id).is_some_and(|account| {
                account_reports_cash(&account) || account_reports_equity(&account)
            })
        })
        .min()
        .or_else(|| open.first().map(|position| position.account_id))
        .or_else(|| {
            cache
                .positions(Some(&venue), None, None, None, None)
                .first()
                .map(|position| position.account_id)
        })
}

// Replaces what `tracked` holds for the venue and account
fn set_missing_prices(
    tracked: &mut MissingPrices,
    venue: Venue,
    account_id: Option<AccountId>,
    unpriced: &AHashSet<InstrumentId>,
) {
    let observations = tracked.entry(venue).or_default();
    if unpriced.is_empty() {
        observations.remove(&account_id);
    } else {
        observations.insert(account_id, unpriced.clone());
    }

    if observations.is_empty() {
        tracked.remove(&venue);
    }
}

// Adds what a cash-reporting account has accrued and not yet received as cash
fn add_accrued_balances(
    account: &AccountAny,
    cache: &Cache,
    values: &mut IndexMap<Currency, Decimal>,
) -> Option<()> {
    if !account_reports_cash(account) {
        return Some(());
    }

    let Some(accrued) = account
        .events_ref()
        .last()
        .and_then(|event| event.info.as_ref())
        .and_then(|info| info.get(BALANCES_ACCRUED_INFO_KEY))
        .and_then(|value| value.as_object())
    else {
        return Some(());
    };

    for (code, amount) in accrued {
        let currency = Currency::try_from_str(code).or_else(|| {
            cache
                .currencies()
                .find(|currency| currency.code.as_str() == code)
                .copied()
        });
        let parsed = currency.zip(
            amount
                .as_str()
                .and_then(|text| text.parse::<Decimal>().ok()),
        );

        let Some((currency, amount)) = parsed else {
            log::error!(
                "Invalid accrued balance for {}: {code} {amount}",
                account.id()
            );
            return None;
        };

        if !values.contains_key(&currency)
            && Money::from_decimal_native(amount, currency).is_ok_and(|money| money.is_zero())
        {
            continue;
        }

        checked_add_decimal_map(values, currency, amount)?;
    }

    Some(())
}

// Cash valuation takes one account on its own: in a sum over several accounts, the whole value of
// a holding would add to another account's balance
fn scope_reports_cash(account_id: Option<&AccountId>, cache: &Cache) -> bool {
    account_id
        .and_then(|id| cache.account_ref(id))
        .is_some_and(|account| account_reports_cash(&account))
}

fn position_is_fiat_pair(position: &Position) -> bool {
    position.is_currency_pair
        && position.quote_currency.currency_type == CurrencyType::Fiat
        && position
            .base_currency
            .is_some_and(|currency| currency.currency_type == CurrencyType::Fiat)
}

// Cash balances already hold a fiat pair in its two currencies, and futures variation as it accrues
fn position_is_in_cash_balance(position: &Position, cache: &Cache) -> bool {
    match position.instrument_class {
        InstrumentClass::Spot => position_is_fiat_pair(position),
        InstrumentClass::Future | InstrumentClass::FuturesSpread => true,
        class => class.is_premium_based() && position_has_futures_style_premium(position, cache),
    }
}

fn position_has_futures_style_premium(position: &Position, cache: &Cache) -> bool {
    cache
        .instrument(&position.instrument_id)
        .is_some_and(|instrument| {
            instrument.premium_style() == Some(OptionPremiumStyle::FuturesStyle)
        })
}

// A holding paid for with cash is missing from a cash balance
fn position_is_paid_with_cash(position: &Position, cache: &Cache) -> bool {
    match position.instrument_class {
        InstrumentClass::Spot => !position_is_fiat_pair(position),
        InstrumentClass::Bond => true,
        class => class.is_premium_based() && !position_has_futures_style_premium(position, cache),
    }
}

// Margin equity adds the mark value of these positions in place of their unrealized PnL
fn position_uses_margin_mark(position: &Position, reports_cash: bool, cache: &Cache) -> bool {
    position_uses_premium_mark(position, cache)
        || reports_cash && position_is_paid_with_cash(position, cache)
}

fn position_uses_premium_mark(position: &Position, cache: &Cache) -> bool {
    position.instrument_class.is_premium_based()
        && !position_uses_option_variation(position, cache)
        && cache
            .account_ref(&position.account_id)
            .is_some_and(|account| account.calculated_account_state())
}

fn position_uses_option_variation(position: &Position, cache: &Cache) -> bool {
    position.instrument_class.is_premium_based()
        && position_has_futures_style_premium(position, cache)
        && cache
            .account_ref(&position.account_id)
            .is_some_and(|account| account.calculated_account_state())
}

// Round only the adjustment and apply the Money bounds after it offsets the exact balance
#[allow(
    clippy::useless_conversion,
    reason = "MoneyRaw is i64 or i128 depending on precision mode"
)]
fn add_amounts(
    equity: &mut IndexMap<Currency, Money>,
    amounts: IndexMap<Currency, Decimal>,
    is_margin: bool,
) -> Option<()> {
    for (currency, amount) in amounts {
        let balance = equity
            .entry(currency)
            .or_insert_with(|| Money::zero(currency));

        if !raw_scales_match(balance.currency.precision, currency.precision) {
            log::error!("Cannot calculate equity: incompatible scales for {currency}");
            return None;
        }

        let precision = if is_margin {
            currency.precision.max(FIXED_PRECISION)
        } else {
            currency.precision
        };

        let exponent = -i8::try_from(amount.scale()).ok()?;
        let adjustment = mantissa_exponent_to_fixed_i128(amount.mantissa(), exponent, precision)
            .inspect_err(|e| log::error!("Cannot convert {currency} equity adjustment: {e}"))
            .ok()?;
        let total = i128::from(balance.raw())
            .checked_add(adjustment)
            .and_then(|raw| MoneyRaw::try_from(raw).ok())
            .and_then(|raw| Money::from_raw_checked(raw, balance.currency).ok());

        let Some(total) = total else {
            log::error!("Cannot calculate equity: {currency} total exceeds Money bounds");
            return None;
        };

        *balance = total;
    }
    Some(())
}

fn decimal_map_to_money(
    map: IndexMap<Currency, Decimal>,
    amount_to_money: impl Fn(Decimal, Currency) -> CorrectnessResult<Money>,
) -> Option<IndexMap<Currency, Money>> {
    map.into_iter()
        .map(|(currency, amount)| {
            amount_to_money(amount, currency)
                .map(|money| (currency, money))
                .inspect_err(|e| log::error!("Cannot convert {currency} amount to Money: {e}"))
        })
        .collect::<Result<_, _>>()
        .ok()
}

fn update_quote_tick(
    cache: &Rc<RefCell<Cache>>,
    clock: &Rc<RefCell<dyn Clock>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    quote: &QuoteTick,
) {
    update_instrument_id(cache, clock, inner, config, &quote.instrument_id);
}

fn update_bar(
    cache: &Rc<RefCell<Cache>>,
    clock: &Rc<RefCell<dyn Clock>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    bar: &Bar,
) {
    if bar.bar_type.spec().price_type == PriceType::Index {
        return;
    }

    let instrument_id = bar.bar_type.instrument_id();
    inner
        .borrow_mut()
        .bar_close_prices
        .insert(instrument_id, bar.close);
    update_instrument_id(cache, clock, inner, config, &instrument_id);
}

pub(crate) fn resolve_account<'a>(
    cache: &'a Cache,
    venue: Option<&Venue>,
    account_id: Option<&AccountId>,
) -> Option<AccountRef<'a>> {
    match (account_id, venue) {
        (Some(account_id), _) => cache.account(account_id),
        (None, Some(venue)) => cache.account_for_venue(venue),
        (None, None) => None,
    }
}

/// Account for an instrument. For instruments routed through an execution provider, the account
/// uses the provider venue (e.g. `IB`) while the instrument carries the exchange
/// MIC (e.g. `IBIS`); on venue miss, fall back to the position-owning account.
fn resolve_account_for_instrument<'a>(
    cache: &'a Cache,
    instrument_id: &InstrumentId,
    account_id: Option<&AccountId>,
) -> Option<AccountRef<'a>> {
    match account_id {
        Some(id) => cache.account(id),
        None => cache.account_for_venue(&instrument_id.venue).or_else(|| {
            cache
                .positions(None, Some(instrument_id), None, None, None)
                .into_iter()
                .next()
                .and_then(|p| cache.account(&p.account_id))
        }),
    }
}

fn wallet_order_reserves_balance(order: &OrderAny) -> bool {
    order.is_open() || order.is_inflight()
}

fn wallet_reservation_orders<'a>(
    cache: &'a Cache,
    instrument_id: &InstrumentId,
    account_id: AccountId,
) -> Vec<OrderRef<'a>> {
    let mut client_order_ids = BTreeSet::new();
    client_order_ids.extend(cache.iter_client_order_ids_open(
        None,
        Some(instrument_id),
        None,
        Some(&account_id),
    ));
    client_order_ids.extend(cache.iter_client_order_ids_inflight(
        None,
        Some(instrument_id),
        None,
        Some(&account_id),
    ));

    client_order_ids
        .into_iter()
        .filter_map(|client_order_id| cache.order(&client_order_id))
        .filter(|order| wallet_order_reserves_balance(order))
        .collect()
}

fn update_instrument_id(
    cache: &Rc<RefCell<Cache>>,
    clock: &Rc<RefCell<dyn Clock>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    instrument_id: &InstrumentId,
) {
    inner
        .borrow_mut()
        .unrealized_pnls
        .shift_remove(instrument_id);

    if inner.borrow().initialized || !inner.borrow().pending_calcs.contains(instrument_id) {
        return;
    }

    let instrument = match cache.borrow().instrument(instrument_id) {
        Some(instrument) => instrument.clone(),
        None => {
            log::error!("Cannot update tick: no instrument found for {instrument_id}");
            return;
        }
    };

    let mut by_account: IndexMap<AccountId, (Vec<OrderAny>, Vec<Position>)> = IndexMap::new();
    {
        let cache_ref = cache.borrow();
        for order in cache_ref
            .orders_open(None, Some(instrument_id), None, None, None)
            .iter()
            .map(|o| (*o).clone())
        {
            if let Some(account_id) = order.account_id() {
                by_account.entry(account_id).or_default().0.push(order);
            }
        }

        for position in cache_ref
            .positions_open(None, Some(instrument_id), None, None, None)
            .iter()
            .map(|p| (*p).clone())
        {
            by_account
                .entry(position.account_id)
                .or_default()
                .1
                .push(position);
        }

        if by_account.is_empty()
            && let Some(account) =
                resolve_account_for_instrument(&cache_ref, instrument_id, None).map(|a| a.cloned())
        {
            by_account.entry(account.id()).or_default();
        }
    }

    if by_account.is_empty() {
        log::error!(
            "Cannot update tick: no account registered for {}",
            instrument_id.venue
        );
        return;
    }

    let ts_event = clock.borrow().timestamp_ns();
    let (ok, has_margin_positions) =
        update_pending_accounts(cache, inner, &instrument, by_account, ts_event);

    let portfolio_clone = Portfolio {
        clock: Rc::clone(clock),
        cache: Rc::clone(cache),
        inner: Rc::clone(inner),
        config,
    };

    let result_unrealized_pnl: Option<Money> =
        portfolio_clone.calculate_unrealized_pnl(instrument_id, None, None, None);

    if ok && (!has_margin_positions || result_unrealized_pnl.is_some()) {
        let mut inner = inner.borrow_mut();
        inner.pending_calcs.remove(instrument_id);
        inner.initialized = inner.pending_calcs.is_empty();
    }
}

fn update_pending_accounts(
    cache: &Rc<RefCell<Cache>>,
    inner: &Rc<RefCell<PortfolioState>>,
    instrument: &InstrumentAny,
    by_account: IndexMap<AccountId, (Vec<OrderAny>, Vec<Position>)>,
    ts_event: UnixNanos,
) -> (bool, bool) {
    let mut ok = true;
    let mut has_margin_positions = false;

    for (account_id, (orders, positions)) in by_account {
        let Some(mut account) = cache.borrow().account(&account_id).map(|a| a.cloned()) else {
            log::error!("Cannot update tick: no account registered for {account_id}");
            ok = false;
            continue;
        };

        has_margin_positions |= matches!(account, AccountAny::Margin(_) if !positions.is_empty());

        if matches!(account, AccountAny::Cash(_) | AccountAny::Margin(_))
            && !account.calculated_account_state()
        {
            continue;
        }

        let orders = if matches!(account, AccountAny::Wallet(_)) {
            wallet_reservation_orders(&cache.borrow(), &instrument.id(), account_id)
                .into_iter()
                .map(|order| (*order).clone())
                .collect()
        } else {
            orders
        };

        let orders_refs: Vec<&OrderAny> = orders.iter().collect();
        let mut account_updated = inner
            .borrow()
            .accounts
            .update_orders_in_place(&mut account, instrument, &orders_refs, ts_event)
            .is_some();

        if !account_updated {
            ok = false;
        }

        if let AccountAny::Margin(margin_account) = &mut account {
            let positions_updated = inner
                .borrow()
                .accounts
                .update_positions_in_place(
                    margin_account,
                    instrument,
                    positions.iter().collect(),
                    ts_event,
                )
                .is_some();
            account_updated |= positions_updated;
            ok &= positions_updated;
        }

        if account_updated {
            cache.borrow_mut().update_account(&account).unwrap();
        }
    }

    (ok, has_margin_positions)
}

fn update_order(
    cache: &Rc<RefCell<Cache>>,
    clock: &Rc<RefCell<dyn Clock>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    event: &OrderEventAny,
    source: OrderUpdateSource,
) {
    let mut mark_pre_position_fill_event = None;

    update_recorded_closes_for_order(cache, inner, config, event);
    if let OrderEventAny::Filled(order_filled) = event {
        match source {
            OrderUpdateSource::Endpoint => {
                mark_pre_position_fill_event = Some(order_filled.event_id);
            }
            OrderUpdateSource::Topic => {
                if inner
                    .borrow_mut()
                    .pre_position_fill_events
                    .remove(&order_filled.event_id)
                {
                    return;
                }
            }
        }
    }

    let account_id = match event.account_id() {
        Some(account_id) => account_id,
        None => {
            return; // No Account Assigned
        }
    };

    // Scoped borrow: must drop before taking the account out of the cache
    let (instrument, calculate_account_state, is_wallet) = {
        let cache_ref = cache.borrow();

        let account = match cache_ref.try_account(&account_id) {
            Ok(account) => account,
            Err(e) => {
                log::error!("Cannot update order: {e}");
                return;
            }
        };

        let (calculate_account_state, is_wallet) = match &*account {
            AccountAny::Margin(margin_account) => {
                (margin_account.base.calculate_account_state, false)
            }
            AccountAny::Cash(cash_account) => (cash_account.base.calculate_account_state, false),
            AccountAny::Betting(betting_account) => {
                (betting_account.base.calculate_account_state, false)
            }
            AccountAny::Wallet(wallet_account) => {
                (wallet_account.base.calculate_account_state, true)
            }
        };

        if !calculate_account_state && !is_wallet {
            return;
        }

        match event {
            OrderEventAny::Submitted(_)
            | OrderEventAny::Accepted(_)
            | OrderEventAny::Canceled(_)
            | OrderEventAny::Expired(_)
            | OrderEventAny::Rejected(_)
            | OrderEventAny::Triggered(_)
            | OrderEventAny::PendingUpdate(_)
            | OrderEventAny::PendingCancel(_)
            | OrderEventAny::ModifyDenied(_)
            | OrderEventAny::ModifyRejected(_)
            | OrderEventAny::CancelDenied(_)
            | OrderEventAny::CancelRejected(_)
            | OrderEventAny::Updated(_)
            | OrderEventAny::Filled(_)
            | OrderEventAny::FillVoided(_) => {}
            _ => {
                return;
            }
        }

        let order = cache_ref.order(&event.client_order_id());
        if order.is_none() && !matches!(event, OrderEventAny::Filled(_)) {
            log::error!(
                "Cannot update order: {} not found in the cache",
                event.client_order_id()
            );
            return; // No Order Found
        }

        if !is_wallet
            && matches!(event, OrderEventAny::Rejected(_))
            && order.is_some_and(|order| {
                !matches!(
                    (order.order_type(), order.ts_accepted()),
                    (OrderType::StopLimit, _)
                        | (
                            OrderType::LimitIfTouched | OrderType::TrailingStopLimit,
                            Some(_)
                        )
                )
            })
        {
            return; // No change to account state
        }

        let instrument = if let Some(instrument) = cache_ref.instrument(&event.instrument_id()) {
            instrument.clone()
        } else {
            log::error!(
                "Cannot update order: no instrument found for {}",
                event.instrument_id()
            );
            return;
        };

        (instrument, calculate_account_state, is_wallet)
    };

    let mut working_account = match take_or_clone_account(cache, account_id) {
        Some(account) => account,
        None => {
            log::error!(
                "Cannot update order: {}",
                AccountLookupError::not_found(account_id)
            );
            return;
        }
    };

    if let OrderEventAny::Filled(order_filled) = event
        && calculate_account_state
    {
        if !instrument.is_spread() {
            let (post_balance, result) =
                inner
                    .borrow()
                    .accounts
                    .update_balances(working_account, &instrument, order_filled);
            working_account = post_balance;

            if let Err(e) = result {
                log::error!("{e}");
                inner
                    .borrow_mut()
                    .balance_error
                    .get_or_insert_with(|| e.to_string());
                cache.borrow_mut().cache_account_owned(working_account);
                inner
                    .borrow_mut()
                    .pre_position_fill_events
                    .extend(mark_pre_position_fill_event);
                return;
            }
        }

        cache.borrow_mut().cache_account_owned(working_account);

        let portfolio_clone = Portfolio {
            clock: Rc::clone(clock),
            cache: Rc::clone(cache),
            inner: Rc::clone(inner),
            config,
        };

        match portfolio_clone.calculate_unrealized_pnl(
            &order_filled.instrument_id,
            None,
            Some(&account_id),
            None,
        ) {
            Some(unrealized_pnl) => {
                inner
                    .borrow_mut()
                    .unrealized_pnls
                    .insert(event.instrument_id(), unrealized_pnl);
            }
            None => {
                // The callee already logged the cause and marked the instrument pending; the
                // usual cause is a book-only run with no price yet, which is not an error
                log::debug!(
                    "Failed to calculate unrealized PnL for {}, marking as pending",
                    event.instrument_id()
                );
            }
        }

        let Some(restored_account) = take_or_clone_account(cache, account_id) else {
            log::error!(
                "Cannot finish fill account update: account {account_id} could not be restored"
            );
            return;
        };
        working_account = restored_account;
    } else if let OrderEventAny::FillVoided(fill_voided) = event
        && calculate_account_state
    {
        cache.borrow_mut().cache_account_owned(working_account);

        let portfolio = Portfolio {
            clock: Rc::clone(clock),
            cache: Rc::clone(cache),
            inner: Rc::clone(inner),
            config,
        };
        {
            let cache_ref = cache.borrow();
            let positions =
                cache_ref.positions_open(None, Some(&fill_voided.instrument_id), None, None, None);
            let positions: Vec<&Position> = positions.iter().map(|position| &**position).collect();
            portfolio.update_net_position(&fill_voided.instrument_id, &positions);
        }

        if let Some(pnl) =
            portfolio.calculate_unrealized_pnl(&fill_voided.instrument_id, None, None, None)
        {
            inner
                .borrow_mut()
                .unrealized_pnls
                .insert(fill_voided.instrument_id, pnl);
        } else {
            inner
                .borrow_mut()
                .unrealized_pnls
                .shift_remove(&fill_voided.instrument_id);
        }

        let _ = portfolio.calculate_realized_pnl(&fill_voided.instrument_id, None, None);

        if !is_wallet {
            log::debug!("Updated {event}");
            return;
        }

        let Some(restored_account) = take_or_clone_account(cache, account_id) else {
            log::error!(
                "Cannot recalculate Wallet reservations: account {account_id} was not restored after fill void"
            );
            return;
        };
        working_account = restored_account;
    }

    // AccountsManager only takes shared cache borrows, so orders stay borrowed from the cache
    let account_state = {
        let cache_ref = cache.borrow();

        let orders_open = if is_wallet {
            wallet_reservation_orders(&cache_ref, &event.instrument_id(), account_id)
        } else {
            cache_ref.orders_open(
                None,
                Some(&event.instrument_id()),
                None,
                Some(&account_id),
                None,
            )
        };

        let orders_open_refs: Vec<&OrderAny> = orders_open.iter().map(|order| &**order).collect();

        inner.borrow().accounts.update_orders_in_place(
            &mut working_account,
            &instrument,
            &orders_open_refs,
            clock.borrow().timestamp_ns(),
        )
    };

    let is_fill = matches!(event, OrderEventAny::Filled(_));
    let suppress_margin_fill_account_state =
        is_fill && matches!(working_account, AccountAny::Margin(_));
    let publish_account_state = !matches!(source, OrderUpdateSource::Endpoint) && !is_fill;

    if !publish_account_state
        && !suppress_margin_fill_account_state
        && let Some(account_state) = account_state.as_ref()
        && let Err(e) = working_account.apply(account_state.clone())
    {
        log::error!("Cannot apply generated account state: {e}");
    }

    let updated_account_id = working_account.id();

    if account_state.is_some() || matches!(event, OrderEventAny::Filled(_)) {
        if let Err(e) = cache.borrow_mut().update_account_owned(working_account) {
            log::error!("Cannot persist updated account {updated_account_id}: {e}");
            return;
        }
    } else {
        cache.borrow_mut().cache_account_owned(working_account);
    }

    // Consumed by the matching `events.order.*` topic handler; engine publishes after every endpoint send
    if let Some(event_id) = mark_pre_position_fill_event {
        inner.borrow_mut().pre_position_fill_events.insert(event_id);
    }

    if let Some(account_state) = account_state {
        if publish_account_state {
            update_account(clock, cache, inner, config, &account_state);
        }
    } else {
        log::debug!("Added pending calculation for {}", instrument.id());
        inner.borrow_mut().pending_calcs.insert(instrument.id());
    }

    log::debug!("Updated {event}");
}

fn take_or_clone_account(cache: &Rc<RefCell<Cache>>, account_id: AccountId) -> Option<AccountAny> {
    let account = cache.borrow_mut().take_account(&account_id);

    account.or_else(|| cache.borrow().account_owned(&account_id))
}

fn on_order_event(
    cache: &Rc<RefCell<Cache>>,
    clock: &Rc<RefCell<dyn Clock>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    event: &OrderEventAny,
) {
    if let OrderEventAny::Filled(order_filled) = event {
        inner
            .borrow_mut()
            .pre_position_fill_events
            .remove(&order_filled.event_id);
        return;
    }

    let account_id = match event.account_id() {
        Some(account_id) => account_id,
        None => return,
    };

    let is_wallet = cache
        .borrow()
        .account(&account_id)
        .is_some_and(|account| matches!(&*account, AccountAny::Wallet(_)));

    match event {
        OrderEventAny::Accepted(_)
        | OrderEventAny::Canceled(_)
        | OrderEventAny::Expired(_)
        | OrderEventAny::Rejected(_)
        | OrderEventAny::Updated(_) => {}
        OrderEventAny::Submitted(_)
        | OrderEventAny::Triggered(_)
        | OrderEventAny::PendingUpdate(_)
        | OrderEventAny::PendingCancel(_)
        | OrderEventAny::ModifyDenied(_)
        | OrderEventAny::ModifyRejected(_)
        | OrderEventAny::CancelDenied(_)
        | OrderEventAny::CancelRejected(_)
        | OrderEventAny::FillVoided(_)
            if is_wallet => {}
        _ => return,
    }

    let account_state = cache
        .borrow()
        .account(&account_id)
        .and_then(|account| account.last_event());

    if let Some(account_state) = account_state {
        update_account(clock, cache, inner, config, &account_state);
    }
}

/// Result of peeking at the cached account inside [`update_position`]: only a margin account
/// with `calculate_account_state` set needs the owned recompute path.
enum AccountPeek {
    MarginRecompute,
    LastEvent(Box<Option<AccountState>>),
    Missing,
}

fn update_position(
    cache: &Rc<RefCell<Cache>>,
    clock: &Rc<RefCell<dyn Clock>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    event: &PositionEvent,
) {
    let instrument_id = event.instrument_id();
    let account_id = event.account_id();

    update_snapshot_timer_state(cache, clock, inner, config, account_id);

    let portfolio_clone = Portfolio {
        clock: Rc::clone(clock),
        cache: Rc::clone(cache),
        inner: Rc::clone(inner),
        config,
    };

    {
        let cache_ref = cache.borrow();
        let refs = cache_ref.positions_open(None, Some(&instrument_id), None, None, None);
        log::debug!("position fresh from cache -> {refs:?}");
        let positions: Vec<&Position> = refs.iter().map(|r| &**r).collect();
        portfolio_clone.update_net_position(&instrument_id, &positions);
    }

    record_closed_position_pnl(cache, inner, config, event);

    if let Some(calculated_unrealized_pnl) =
        portfolio_clone.calculate_unrealized_pnl(&instrument_id, None, None, None)
    {
        inner
            .borrow_mut()
            .unrealized_pnls
            .insert(event.instrument_id(), calculated_unrealized_pnl);
    } else {
        log::debug!(
            "Failed to calculate unrealized PnL for {}, marking as pending",
            event.instrument_id()
        );
        inner
            .borrow_mut()
            .pending_calcs
            .insert(event.instrument_id());
    }

    if !has_bounded_realized_pnl(&portfolio_clone, &instrument_id)
        && portfolio_clone
            .calculate_realized_pnl(&instrument_id, None, None)
            .is_none()
    {
        log::warn!(
            "Failed to calculate realized PnL for {}, marking as pending",
            event.instrument_id()
        );
        inner
            .borrow_mut()
            .pending_calcs
            .insert(event.instrument_id());
    }

    // A PnL-only adjustment such as a funding payment leaves margins unchanged, and the balance
    // change arrives as its own account state, so this publishes that state once instead of
    // recomputing a copy of it under a new event id.
    let pnl_only = matches!(
        event,
        PositionEvent::PositionAdjusted(adjustment) if adjustment.quantity_change.is_none()
    );

    // Peek under a borrow: the account event log grows per fill, so a clone here was O(n)
    let peek = {
        let cache_ref = cache.borrow();
        match cache_ref.account(&account_id) {
            Some(account) => match &*account {
                AccountAny::Margin(margin_account)
                    if margin_account.calculate_account_state && !pnl_only =>
                {
                    AccountPeek::MarginRecompute
                }
                account => AccountPeek::LastEvent(Box::new(account.last_event())),
            },
            None => AccountPeek::Missing,
        }
    };
    let account_state_to_publish = match peek {
        AccountPeek::MarginRecompute => {
            recompute_margin_account(cache, clock, inner, account_id, &instrument_id)
        }
        AccountPeek::LastEvent(last_event) => *last_event,
        AccountPeek::Missing => {
            log::error!(
                "Cannot update position: no account registered for {}",
                event.account_id()
            );
            None
        }
    };

    if let Some(account_state) = account_state_to_publish {
        // A settlement adjusts every open position, so later adjustments find the state published
        let already_published = pnl_only
            && inner
                .borrow()
                .last_published_account_states
                .get(&account_id)
                .is_some_and(|event_id| *event_id == account_state.event_id);

        if !already_published {
            update_account(clock, cache, inner, config, &account_state);
        }
    }
}

fn has_bounded_realized_pnl(portfolio: &Portfolio, instrument_id: &InstrumentId) -> bool {
    let cache = portfolio.cache.borrow();

    let Some(account) = cache.account_for_venue(&instrument_id.venue) else {
        return false;
    };

    let currency = portfolio.conversion_base_currency(&account);
    cache.position_realized_pnl_is_bounded(instrument_id, currency)
}

/// Recalculates the margin account for `instrument_id` from the currently open positions.
///
/// Moves the account out of the cache for the recompute instead of cloning it, then moves it
/// back without a database write when the recompute produces no new state.
fn recompute_margin_account(
    cache: &Rc<RefCell<Cache>>,
    clock: &Rc<RefCell<dyn Clock>>,
    inner: &Rc<RefCell<PortfolioState>>,
    account_id: AccountId,
    instrument_id: &InstrumentId,
) -> Option<AccountState> {
    let instrument = { cache.borrow().instrument(instrument_id).cloned() };
    let Some(instrument) = instrument else {
        log::error!("Cannot update position: no instrument found for {instrument_id}");
        let cache_ref = cache.borrow();
        return cache_ref
            .account(&account_id)
            .and_then(|account| account.last_event());
    };

    // Bind the taken account so the mutable cache borrow drops before the recompute
    let taken_account = cache.borrow_mut().take_account(&account_id);
    let mut account = taken_account?;
    let AccountAny::Margin(margin_account) = &mut account else {
        // The caller peeked a margin account, so this only restores an unexpected account type
        return restore_cached_account(cache, account);
    };

    let recomputed = {
        let cache_ref = cache.borrow();
        let refs =
            cache_ref.positions_open(None, Some(instrument_id), None, Some(&account_id), None);
        let positions: Vec<&Position> = refs.iter().map(|r| &**r).collect();
        inner.borrow_mut().accounts.update_positions_in_place(
            margin_account,
            &instrument,
            positions,
            clock.borrow().timestamp_ns(),
        )
    };

    match recomputed {
        Some(account_state) => {
            cache.borrow_mut().update_account_owned(account).unwrap();
            Some(account_state)
        }
        None => restore_cached_account(cache, account),
    }
}

/// Returns the `account` to the cache without a database write and reports its last state event.
fn restore_cached_account(cache: &Rc<RefCell<Cache>>, account: AccountAny) -> Option<AccountState> {
    let last_event = account.last_event();
    cache.borrow_mut().cache_account_owned(account);

    last_event
}

fn record_closed_position_pnl(
    cache: &Rc<RefCell<Cache>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    event: &PositionEvent,
) {
    let position_id = match event {
        PositionEvent::PositionOpened(event) => event.position_id,
        PositionEvent::PositionChanged(event) => event.position_id,
        PositionEvent::PositionClosed(event) => event.position_id,
        PositionEvent::PositionAdjusted(event) => event.position_id,
    };

    let cache_ref = cache.borrow();
    let Some(position) = cache_ref.position(&position_id) else {
        return;
    };

    update_recorded_close(&cache_ref, &mut inner.borrow_mut(), config, &position);
}

fn update_recorded_closes_for_order(
    cache: &RefCell<Cache>,
    inner: &RefCell<PortfolioState>,
    config: PortfolioConfig,
    event: &OrderEventAny,
) {
    let OrderEventAny::FillVoided(voided) = event else {
        return;
    };

    let cache = cache.borrow();
    let positions = cache.positions(
        None,
        Some(&voided.instrument_id),
        None,
        Some(&voided.account_id),
        None,
    );
    let mut state = inner.borrow_mut();

    for position in positions {
        if position
            .fill_voids
            .last()
            .is_some_and(|correction| correction.event.event_id == voided.event_id)
        {
            update_recorded_close(&cache, &mut state, config, &position);
        }
    }
}

fn update_recorded_close(
    cache: &Cache,
    state: &mut PortfolioState,
    config: PortfolioConfig,
    position: &Position,
) {
    if let Some(voided) = position.fill_voids.last()
        && state.processed_fill_voids.get(&position.id) != Some(&voided.event.event_id)
    {
        reconcile_recorded_closes(cache, state, config, position);
        state
            .processed_fill_voids
            .insert(position.id, voided.event.event_id);
    }

    if position.is_closed() {
        let cycle = ClosedPositionCycle::new(position.id, position);
        record_close(cache, state, config, position, cycle);
    }
}

fn record_close(
    cache: &Cache,
    state: &mut PortfolioState,
    config: PortfolioConfig,
    position: &Position,
    cycle: ClosedPositionCycle,
) {
    let Some(pnl) = position.realized_pnl else {
        return;
    };

    state.recorded_closes.entry(cycle).or_insert_with(|| {
        let account_id = trade_close_account(position, cycle, &position.replay_events);

        RecordedClose {
            pnl,
            pnl_converted: converted_realized_pnl(cache, config, position, account_id, pnl),
            ts_event: position.ts_last,
            fee_only_account: (position.events.is_empty() && cycle.last_fill_id.is_some())
                .then_some(account_id),
        }
    });
}

fn reconcile_recorded_closes(
    cache: &Cache,
    state: &mut PortfolioState,
    config: PortfolioConfig,
    position: &Position,
) {
    let replayed = match position.replay_closed_cycles() {
        Ok(replayed) => replayed,
        Err(e) => {
            log::warn!(
                "Cannot recover replayed trade closes for {}: {e}",
                position.id
            );
            return;
        }
    };

    let replayed_fill_ids: AHashSet<_> = position
        .replay_events
        .iter()
        .filter_map(|event| match event {
            PositionReplayEvent::Filled(fill) => Some(fill.event_id),
            _ => None,
        })
        .collect();

    let snapshots = cache.position_trade_snapshots(&position.id);
    let replayed_by_cycle: AHashMap<_, _> = replayed
        .iter()
        .map(|close| (ClosedPositionCycle::new(position.id, close), close))
        .collect();

    for snapshot in &snapshots {
        let cycle = ClosedPositionCycle::new(position.id, snapshot);
        if cycle
            .last_fill_id
            .is_some_and(|id| replayed_fill_ids.contains(&id))
            && !replayed_by_cycle
                .get(&cycle)
                .is_some_and(|close| same_trade_close(close, snapshot))
        {
            state.invalidated_trade_snapshots.insert(snapshot.id);
        }
    }

    let surviving: AHashMap<_, _> = snapshots
        .iter()
        .filter(|snapshot| !state.invalidated_trade_snapshots.contains(&snapshot.id))
        .chain(&replayed)
        .chain(position.is_closed().then_some(position))
        .map(|snapshot| (ClosedPositionCycle::new(position.id, snapshot), snapshot))
        .collect();

    state.recorded_closes.retain(|cycle, close| {
        cycle.position_id != position.id
            || surviving
                .get(cycle)
                .is_some_and(|snapshot| close.matches(snapshot))
            || cycle
                .last_fill_id
                .is_some_and(|id| !replayed_fill_ids.contains(&id))
    });

    record_replayed_closes(cache, state, config, position.id, &replayed);
}

fn record_replayed_closes(
    cache: &Cache,
    state: &mut PortfolioState,
    config: PortfolioConfig,
    position_id: PositionId,
    replayed: &[Position],
) {
    let snapshots = cache.position_snapshots(Some(&position_id), None);
    let archived: AHashMap<_, _> = snapshots
        .iter()
        .filter(|snapshot| !state.invalidated_trade_snapshots.contains(&snapshot.id))
        .map(|snapshot| (ClosedPositionCycle::new(position_id, snapshot), snapshot))
        .collect();

    for close in replayed {
        let cycle = ClosedPositionCycle::new(position_id, close);

        if archived
            .get(&cycle)
            .is_some_and(|snapshot| same_trade_close(close, snapshot))
        {
            continue;
        }

        record_close(cache, state, config, close, cycle);
    }
}

fn collect_trade_snapshots(
    cache: &Cache,
    state: &PortfolioState,
    position: &Position,
    trades: &mut PortfolioAnalyzer,
) -> Vec<Position> {
    let current_cycle = ClosedPositionCycle::new(position.id, position);
    let mut snapshots = cache.position_trade_snapshots(&position.id);
    let mut seen = AHashSet::new();
    snapshots.retain(|snapshot| {
        let cycle = ClosedPositionCycle::new(position.id, snapshot);
        !state.invalidated_trade_snapshots.contains(&snapshot.id)
            && !duplicates_trade_close(position, current_cycle, snapshot, cycle)
            && (cycle.last_fill_id.is_none()
                || seen.insert((cycle, snapshot.ts_last, snapshot.realized_pnl)))
    });

    let mut counts = if snapshots
        .iter()
        .any(|snapshot| legacy_fee_close_key(snapshot).is_some())
    {
        fee_close_counts(state, position, &snapshots)
    } else {
        AHashMap::new()
    };

    for snapshot in &snapshots {
        // Legacy frames lack a fill ID and may inherit an unrelated opening order,
        // so an identified close can hide a distinct legacy fee with the same account, time, and PnL.
        if let Some(count) = legacy_fee_close_key(snapshot).and_then(|key| counts.get_mut(&key))
            && *count > 0
        {
            *count -= 1;
        } else {
            let cycle = ClosedPositionCycle::new(position.id, snapshot);
            state.add_unrecorded_trade(trades, snapshot, Some(cycle));
        }
    }

    snapshots
}

fn legacy_fee_close_key(snapshot: &Position) -> Option<(AccountId, UnixNanos, Money)> {
    let pnl = snapshot.realized_pnl?;
    (snapshot.fee_only_fill_id.is_none()
        && snapshot.events.is_empty()
        && snapshot.ts_closed == Some(UnixNanos::default())
        && snapshot
            .commissions
            .contains_key(&snapshot.settlement_currency))
    .then_some((snapshot.account_id, snapshot.ts_last, pnl))
}

fn fee_close_counts(
    state: &PortfolioState,
    position: &Position,
    snapshots: &[Position],
) -> AHashMap<(AccountId, UnixNanos, Money), usize> {
    let mut identified = AHashMap::new();

    for close in snapshots
        .iter()
        .chain(position.is_closed().then_some(position))
    {
        if close.events.is_empty()
            && let Some(pnl) = close.realized_pnl
        {
            let cycle = ClosedPositionCycle::new(position.id, close);
            if cycle.last_fill_id.is_some() {
                identified.insert(
                    cycle,
                    (
                        trade_close_account(close, cycle, &position.replay_events),
                        close.ts_last,
                        pnl,
                    ),
                );
            }
        }
    }

    for (cycle, close) in &state.recorded_closes {
        if cycle.position_id == position.id
            && let Some(account_id) = close.fee_only_account
        {
            identified.insert(*cycle, (account_id, close.ts_event, close.pnl));
        }
    }

    let mut counts = AHashMap::new();
    for key in identified.into_values() {
        *counts.entry(key).or_default() += 1;
    }

    counts
}

fn duplicates_trade_close(
    position: &Position,
    current_cycle: ClosedPositionCycle,
    snapshot: &Position,
    snapshot_cycle: ClosedPositionCycle,
) -> bool {
    position.is_closed()
        && current_cycle.last_fill_id.is_some()
        && current_cycle == snapshot_cycle
        && same_trade_close(position, snapshot)
}

fn same_trade_close(position: &Position, snapshot: &Position) -> bool {
    position.realized_pnl == snapshot.realized_pnl && position.ts_last == snapshot.ts_last
}

fn trade_close_account(
    position: &Position,
    cycle: ClosedPositionCycle,
    replay_events: &[PositionReplayEvent],
) -> AccountId {
    let opening = position.events.first().or_else(|| {
        let fill_id = cycle.last_fill_id?;
        replay_events.iter().find_map(|event| match event {
            PositionReplayEvent::Filled(fill) if fill.event_id == fill_id => Some(fill),
            _ => None,
        })
    });

    opening
        .map(|fill| fill.account_id)
        .or_else(|| position.adjustment_pnl_account_id())
        .unwrap_or(position.account_id)
}

fn converted_realized_pnl(
    cache_ref: &Cache,
    config: PortfolioConfig,
    position: &Position,
    account_id: AccountId,
    realized_pnl: Money,
) -> Option<Money> {
    let position_id = position.id;
    let account = cache_ref.account(&account_id)?;
    let base_currency = account.base_currency()?;

    if realized_pnl.currency == base_currency {
        return None;
    }

    let xrate = if config.use_mark_xrates {
        cache_ref
            .get_mark_xrate(realized_pnl.currency, base_currency)
            .and_then(|xrate| Decimal::try_from(xrate).ok())
    } else {
        cache_ref.get_xrate(
            position.instrument_id.venue,
            realized_pnl.currency,
            base_currency,
            PriceType::Mid,
        )
    };

    let Some(xrate) = xrate else {
        log::warn!(
            "Cannot record account-currency realized PnL for {position_id}: conversion failed from {} to {base_currency}",
            realized_pnl.currency
        );
        return None;
    };

    let amount = (realized_pnl.as_decimal() * xrate).round_dp(u32::from(base_currency.precision));
    match Money::from_decimal(amount, base_currency) {
        Ok(amount) => Some(amount),
        Err(e) => {
            log::warn!("Cannot record account-currency realized PnL for {position_id}: {e}");
            None
        }
    }
}

fn update_account(
    clock: &Rc<RefCell<dyn Clock>>,
    cache: &Rc<RefCell<Cache>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    event: &AccountState,
) {
    let already_applied = {
        cache
            .borrow()
            .account(&event.account_id)
            .and_then(|account| account.last_event())
            .is_some_and(|last_event| last_event.event_id == event.event_id)
    };

    if !already_applied && let Err(e) = cache.borrow_mut().update_account_state(event) {
        log::error!("Failed to update account state: {e}");
        return;
    }

    // Throttled logging logic
    let mut inner_ref = inner.borrow_mut();
    let should_log = if inner_ref.min_account_state_logging_interval_ns.is_zero() {
        true
    } else {
        let current_ts = event.ts_init;
        let last_ts = inner_ref
            .last_account_state_log_ts
            .get(&event.account_id)
            .copied()
            .unwrap_or_default();

        // Saturating: an out-of-order event carrying an earlier `ts_init` keeps the throttle
        // engaged rather than wrapping into an interval that always logs.
        if last_ts.is_zero()
            || current_ts.saturating_duration_since(last_ts)
                >= inner_ref.min_account_state_logging_interval_ns
        {
            inner_ref
                .last_account_state_log_ts
                .insert(event.account_id, current_ts);
            true
        } else {
            false
        }
    };

    if should_log {
        log::info!("Updated {event}");
    }
    drop(inner_ref);

    register_equity_curve_account(clock, cache, inner, config, event.account_id);
    inner
        .borrow_mut()
        .last_published_account_states
        .insert(event.account_id, event.event_id);
    msgbus::publish_account_state(format!("events.account.{}", event.account_id).into(), event);
}

fn equity_curve_timer_name(account_id: AccountId) -> String {
    format!("{EQUITY_CURVE_TIMER_PREFIX}{account_id}")
}

fn register_equity_curve_account(
    clock: &Rc<RefCell<dyn Clock>>,
    cache: &Rc<RefCell<Cache>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    account_id: AccountId,
) {
    if !config.equity_curve {
        return;
    }

    let is_new = {
        let mut inner = inner.borrow_mut();
        if inner.equity_curve_finalized {
            return;
        }
        inner.equity_curve_accounts.insert(account_id)
    };

    if !is_new {
        return;
    }

    arm_equity_curve_timer(clock, cache, inner, config, account_id);
    let ts_event = clock.borrow().timestamp_ns();
    emit_snapshot(cache, clock, inner, config, account_id, ts_event, true);
}

fn arm_equity_curve_timer(
    clock: &Rc<RefCell<dyn Clock>>,
    cache: &Rc<RefCell<Cache>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    account_id: AccountId,
) {
    let day = DurationNanos::from_days(1);
    let Some(next_day) = clock.borrow().timestamp_ns().floor(day).checked_add(day) else {
        log::error!("Failed to calculate next equity curve sample for {account_id}");
        return;
    };
    let timer_name = equity_curve_timer_name(account_id);
    let cache_weak = Rc::downgrade(cache);
    let clock_weak = Rc::downgrade(clock);
    let inner_weak = Rc::downgrade(inner);

    let callback: Rc<dyn Fn(TimeEvent)> = Rc::new(move |event| {
        let Some(cache) = cache_weak.upgrade() else {
            return;
        };
        let Some(clock) = clock_weak.upgrade() else {
            return;
        };
        let Some(inner) = inner_weak.upgrade() else {
            return;
        };

        emit_snapshot(
            &cache,
            &clock,
            &inner,
            config,
            account_id,
            event.ts_event,
            false,
        );
    });

    if let Err(e) = clock.borrow_mut().set_timer_ns(
        &timer_name,
        day,
        Some(next_day),
        None,
        Some(TimeEventCallback::from(callback)),
        Some(false),
        Some(true),
    ) {
        log::error!("Failed to arm portfolio equity curve timer for {account_id}: {e}");
    }
}

fn snapshot_timer_name(account_id: AccountId) -> String {
    format!("{SNAPSHOT_TIMER_PREFIX}{account_id}")
}

/// Returns whether the timer name uses a portfolio snapshot namespace.
///
/// Backtests use this classification so snapshot-only timestamps do not release older
/// latency-deferred commands.
#[doc(hidden)]
#[must_use]
pub fn is_snapshot_timer(name: &str) -> bool {
    name.starts_with(EQUITY_CURVE_TIMER_PREFIX) || name.starts_with(SNAPSHOT_TIMER_PREFIX)
}

fn update_snapshot_timer_state(
    cache: &Rc<RefCell<Cache>>,
    clock: &Rc<RefCell<dyn Clock>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    account_id: AccountId,
) {
    if config.snapshot_interval_ms.is_none() {
        return;
    }

    let current_count = cache
        .borrow()
        .positions_open(None, None, None, Some(&account_id), None)
        .len();

    let prev_count = inner
        .borrow()
        .account_open_positions
        .get(&account_id)
        .copied()
        .unwrap_or(0);

    inner
        .borrow_mut()
        .account_open_positions
        .insert(account_id, current_count);

    if prev_count == 0 && current_count > 0 {
        arm_snapshot_timer(cache, clock, inner, config, account_id);
    } else if prev_count > 0 && current_count == 0 {
        clock
            .borrow_mut()
            .cancel_timer(&snapshot_timer_name(account_id));
    }
}

fn arm_snapshot_timer(
    cache: &Rc<RefCell<Cache>>,
    clock: &Rc<RefCell<dyn Clock>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    account_id: AccountId,
) {
    let interval_ms = match config.snapshot_interval_ms {
        Some(ms) if ms > 0 => ms,
        _ => return,
    };
    let Ok(interval_ns) = DurationNanos::try_from_millis(interval_ms) else {
        log::error!("Failed to calculate portfolio snapshot interval for {account_id}");
        return;
    };
    let timer_name = snapshot_timer_name(account_id);

    let cache_weak = Rc::downgrade(cache);
    let clock_weak = Rc::downgrade(clock);
    let inner_weak = Rc::downgrade(inner);

    let callback: Rc<dyn Fn(TimeEvent)> = Rc::new(move |event| {
        let cache = match cache_weak.upgrade() {
            Some(c) => c,
            None => return,
        };
        let clock = match clock_weak.upgrade() {
            Some(c) => c,
            None => return,
        };
        let inner = match inner_weak.upgrade() {
            Some(i) => i,
            None => return,
        };

        emit_snapshot(
            &cache,
            &clock,
            &inner,
            config,
            account_id,
            event.ts_event,
            false,
        );
    });

    if let Err(e) = clock.borrow_mut().set_timer_ns(
        &timer_name,
        interval_ns,
        None,
        None,
        Some(TimeEventCallback::from(callback)),
        Some(true),
        Some(false),
    ) {
        log::error!("Failed to arm portfolio snapshot timer for {account_id}: {e}");
    }
}

fn emit_snapshot(
    cache: &Rc<RefCell<Cache>>,
    clock: &Rc<RefCell<dyn Clock>>,
    inner: &Rc<RefCell<PortfolioState>>,
    config: PortfolioConfig,
    account_id: AccountId,
    ts_event: nautilus_core::UnixNanos,
    is_registration: bool,
) {
    let mut portfolio = Portfolio {
        cache: Rc::clone(cache),
        clock: Rc::clone(clock),
        inner: Rc::clone(inner),
        config,
    };

    // Skip the missing-price tracker: no caller refreshes the account scope between
    // scheduled samples. The snapshot still reports its unpriced instruments.
    let mut snapshot = match portfolio.build_snapshot_inner(account_id, false) {
        Some(snapshot) => snapshot,
        None => return,
    };
    // Stamp the snapshot with the timer's scheduled fire time so the cadence
    // is preserved even if the dispatcher batches or runs late. ts_init stays
    // the construction time set by build_snapshot.
    snapshot.ts_event = ts_event;
    snapshot.is_registration = is_registration;

    msgbus::publish_portfolio_snapshot(format!("events.portfolio.{account_id}").into(), &snapshot);

    let mut inner_mut = inner.borrow_mut();
    push_bounded(
        &mut inner_mut.portfolio_snapshots,
        account_id,
        snapshot,
        SNAPSHOT_BUFFER_CAP,
    );
}

/// Appends `snapshot` onto the per-account ring, dropping the oldest entry when at `cap`.
fn push_bounded(
    snapshots: &mut AHashMap<AccountId, VecDeque<PortfolioSnapshot>>,
    account_id: AccountId,
    snapshot: PortfolioSnapshot,
    cap: usize,
) {
    let ring = snapshots.entry(account_id).or_default();
    if ring.len() == cap {
        ring.pop_front();
    }
    ring.push_back(snapshot);
}

#[cfg(test)]
mod tests {
    use nautilus_common::clock::VirtualClock;
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        accounts::MarginAccount,
        enums::{AccountType, OmsType, OrderSide},
        events::order::spec::OrderFilledSpec,
        identifiers::{AccountId, Symbol},
        instruments::stubs::option_contract_appl,
        types::{Quantity, money::MONEY_RAW_MAX},
    };
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_decimal_map_to_money_rejects_partial_currency_buckets() {
        let usd = Currency::USD();
        let amount = Money::from_raw(MONEY_RAW_MAX / 4 * 3, usd).as_decimal();
        let values = IndexMap::from([(Currency::EUR(), Decimal::ONE), (usd, amount + amount)]);

        assert_eq!(decimal_map_to_money(values, Money::from_decimal), None);
    }

    #[rstest]
    fn test_equity_values_hedged_option_positions_on_both_quote_sides(
        #[values(false, true)] other_owner: bool,
    ) {
        let usd = Currency::USD();
        let venue = Venue::from("SIM");

        let mut portfolio = Portfolio::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            Rc::new(RefCell::new(Cache::new(None, None))),
            None,
        );

        let account_id = AccountId::from("SIM-001");
        let cash = Money::from("100 USD");

        let state = AccountState::new(
            account_id,
            AccountType::Margin,
            vec![AccountBalance::new(cash, Money::zero(usd), cash)],
            vec![],
            true,
            UUID4::new(),
            0.into(),
            0.into(),
            Some(usd),
        );

        let mut account = MarginAccount::new(state.clone(), true);
        account.initialize_option_variations();

        let mut option = option_contract_appl();
        option.id = InstrumentId::from("OPTION.SIM");
        option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
        let instrument = option.into_any();

        {
            let mut cache = portfolio.cache.borrow_mut();
            cache.add_instrument(instrument.clone()).unwrap();

            for (side, price, id) in [
                (OrderSide::Buy, "110.00", "LONG"),
                (OrderSide::Sell, "90.00", "SHORT"),
            ] {
                let fill = OrderFilledSpec::builder()
                    .instrument_id(instrument.id())
                    .account_id(account_id)
                    .order_side(side)
                    .last_qty(Quantity::from(1))
                    .last_px(Price::from(price))
                    .currency(usd)
                    .position_id(PositionId::new(id))
                    .build();
                account
                    .record_option_variation_fill(&instrument, &fill)
                    .unwrap();
                let position = Position::new(&instrument, fill);
                cache.add_position(&position, OmsType::Hedging).unwrap();
            }

            let qty = Quantity::from(1);

            let quote = QuoteTick::new(
                instrument.id(),
                Price::from("90.00"),
                Price::from("110.00"),
                qty,
                qty,
                1.into(),
                1.into(),
            );

            cache.add_quote(quote).unwrap();
            cache.cache_account_owned(AccountAny::Margin(account));

            if other_owner {
                let mut state = state;
                state.account_id = AccountId::from("OTHER-001");
                let mut other = MarginAccount::new(state, true);
                other.initialize_option_variations();
                let fill = OrderFilledSpec::builder()
                    .instrument_id(instrument.id())
                    .account_id(other.id())
                    .order_side(OrderSide::Buy)
                    .last_qty(Quantity::from(1))
                    .last_px(Price::from("105.00"))
                    .currency(usd)
                    .position_id(PositionId::new("OTHER-LONG"))
                    .build();
                other
                    .record_option_variation_fill(&instrument, &fill)
                    .unwrap();
                let position = Position::new(&instrument, fill);
                cache.add_position(&position, OmsType::Hedging).unwrap();
                cache.cache_account_owned(AccountAny::Margin(other));
            }
        }

        assert_eq!(
            portfolio.equity(&venue, Some(&account_id))[&usd],
            Money::from("60 USD")
        );
        let snapshot = portfolio.build_snapshot(&account_id).unwrap();
        assert_eq!(snapshot.total_equity, vec![Money::from("60 USD")]);
        assert!(!snapshot.is_stale);

        let venue_equity = if other_owner { "45 USD" } else { "60 USD" };
        assert_eq!(
            portfolio.equity(&venue, None)[&usd],
            Money::from(venue_equity)
        );
    }

    #[rstest]
    fn test_snapshot_flags_overflowing_flat_option_variation() {
        let usd = Currency::USD();

        let mut portfolio = Portfolio::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            Rc::new(RefCell::new(Cache::new(None, None))),
            None,
        );

        let account_id = AccountId::from("SIM-001");
        let cash = Money::from("100 USD");

        let state = AccountState::new(
            account_id,
            AccountType::Margin,
            vec![AccountBalance::new(cash, Money::zero(usd), cash)],
            vec![],
            true,
            UUID4::new(),
            0.into(),
            0.into(),
            Some(usd),
        );

        let mut account = MarginAccount::new(state, true);
        account.initialize_option_variations();
        let mut option = option_contract_appl();
        option.id = InstrumentId::from("OPTION.SIM");
        option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
        let instrument = option.into_any();
        let amount = Money::from_raw(MONEY_RAW_MAX / 2, usd)
            .as_decimal()
            .round_dp(2);
        let price = Price::from_decimal(amount).unwrap();
        for (side, price) in [(OrderSide::Buy, price), (OrderSide::Sell, Price::zero(2))] {
            let fill = OrderFilledSpec::builder()
                .instrument_id(instrument.id())
                .account_id(account_id)
                .order_side(side)
                .last_qty(Quantity::from(3))
                .last_px(price)
                .currency(usd)
                .build();
            account
                .record_option_variation_fill(&instrument, &fill)
                .unwrap();
        }

        {
            let mut cache = portfolio.cache.borrow_mut();
            cache.add_instrument(instrument.clone()).unwrap();
            cache.cache_account_owned(AccountAny::Margin(account));
        }

        let snapshot = portfolio.build_snapshot(&account_id).unwrap();
        assert_eq!(snapshot.total_equity, vec![cash]);
        assert_eq!(snapshot.unpriced_instruments, vec![instrument.id()]);
        assert!(snapshot.is_stale);
    }

    #[rstest]
    #[case::positive_cash(true)]
    #[case::negative_cash(false)]
    fn test_reported_snapshot_nets_venue_pnl_before_cash(#[case] positive_cash: bool) {
        let mut portfolio = Portfolio::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            Rc::new(RefCell::new(Cache::new(None, None))),
            None,
        );
        let account_id = AccountId::new("BROKER-001");
        let cash_value = Money::from_raw(MONEY_RAW_MAX / 4 * 3, Currency::USD())
            .as_decimal()
            .round_dp(2);

        let cash = Money::from_decimal(
            if positive_cash {
                cash_value
            } else {
                -cash_value
            },
            Currency::USD(),
        )
        .unwrap();

        portfolio.update_account(&AccountState::new(
            account_id,
            AccountType::Margin,
            vec![AccountBalance::new(
                cash,
                Money::zero(Currency::USD()),
                cash,
            )],
            vec![],
            true,
            UUID4::new(),
            0.into(),
            0.into(),
            Some(Currency::USD()),
        ));
        let pnl = Money::from_raw(MONEY_RAW_MAX / 3, Currency::USD())
            .as_decimal()
            .round_dp(2);
        let mark = Price::from_decimal(pnl + Decimal::ONE).unwrap();
        let venues = AHashSet::from_iter([Venue::new("VENUE1"), Venue::new("VENUE2")]);

        // Put the overflowing PnL first regardless of the hash iteration order
        for (index, venue) in venues.iter().enumerate() {
            let mut option = option_contract_appl();
            option.id = InstrumentId::new(Symbol::new("OPTION"), *venue);
            let instrument = InstrumentAny::OptionContract(option);

            let side = if (index == 0) == positive_cash {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            };

            let fill = OrderFilledSpec::builder()
                .instrument_id(instrument.id())
                .account_id(account_id)
                .order_side(side)
                .last_qty(Quantity::from("1"))
                .last_px(Price::from("1.00"))
                .currency(Currency::USD())
                .position_id(PositionId::new(format!("P-{venue}")))
                .build();
            let position = Position::new(&instrument, fill);
            let mut cache = portfolio.cache.borrow_mut();
            cache.add_instrument(instrument.clone()).unwrap();
            cache.add_position(&position, OmsType::Hedging).unwrap();
            cache
                .add_mark_price(MarkPriceUpdate::new(
                    instrument.id(),
                    mark,
                    0.into(),
                    0.into(),
                ))
                .unwrap();
        }

        let account = portfolio
            .cache
            .borrow()
            .account_ref(&account_id)
            .unwrap()
            .clone_without_events();
        let mut unpriced = AHashMap::new();
        let unrealized = IndexMap::from([(Currency::USD(), Money::zero(Currency::USD()))]);
        let equity =
            portfolio.calculate_snapshot_equity(&account, &venues, &unrealized, &mut unpriced);
        let snapshot = portfolio.build_snapshot(&account_id).unwrap();

        assert_eq!(equity, Some(IndexMap::from([(Currency::USD(), cash)])));
        assert_eq!(snapshot.unrealized_pnls, vec![Money::zero(Currency::USD())]);
        assert_eq!(snapshot.total_equity, vec![cash]);
        assert_eq!(unpriced, AHashMap::new());
        assert_eq!(snapshot.unpriced_instruments, Vec::<InstrumentId>::new());
        assert!(!snapshot.is_stale);
    }

    #[rstest]
    #[case::equity_curve(equity_curve_timer_name(AccountId::new("SIM-001")), true)]
    #[case::snapshot(snapshot_timer_name(AccountId::new("SIM-001")), true)]
    #[case::strategy("settlement".to_string(), false)]
    #[case::similar_name("portfolio_snapshot_strategy".to_string(), false)]
    fn test_is_snapshot_timer(#[case] name: String, #[case] expected: bool) {
        assert_eq!(is_snapshot_timer(&name), expected);
    }

    fn mk_snapshot(seq: u64) -> PortfolioSnapshot {
        PortfolioSnapshot::new(
            AccountId::new("SIM-001"),
            AccountType::Cash,
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            false,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            UUID4::new(),
            UnixNanos::from(seq),
            UnixNanos::from(seq),
        )
    }

    #[rstest]
    fn push_bounded_drops_oldest_when_at_cap() {
        let account_id = AccountId::new("SIM-001");
        let mut snapshots: AHashMap<AccountId, VecDeque<PortfolioSnapshot>> = AHashMap::new();

        for seq in 0..5 {
            push_bounded(&mut snapshots, account_id, mk_snapshot(seq), 3);
        }

        let ring = snapshots.get(&account_id).expect("ring exists");
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.front().unwrap().ts_event, UnixNanos::from(2));
        assert_eq!(ring.back().unwrap().ts_event, UnixNanos::from(4));
    }
}
