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

//! Sandbox execution client implementation.

use std::{
    cell::{Cell, RefCell},
    collections::BinaryHeap,
    fmt::Debug,
    rc::{Rc, Weak},
};

use ahash::{AHashMap, AHashSet};
use async_trait::async_trait;
use nautilus_common::{
    cache::{Cache, CacheConfig},
    clients::{ExecutionClient, generate_mass_status},
    clock::Clock,
    factories::OrderEventFactory,
    live::try_get_exec_event_sender,
    messages::{
        ExecutionEvent,
        execution::{
            BatchCancelOrders, BatchModifyOrders, CancelAllOrders, CancelOrder,
            GenerateFillReports, GenerateOrderStatusReport, GenerateOrderStatusReports,
            GeneratePositionStatusReports, ModifyOrder, QueryAccount, QueryOrder, SubmitOrder,
            SubmitOrderList, TradingCommand,
        },
    },
    msgbus::{
        self, InstrumentSubscription, MStr, MessageBus, MessagingSwitchboard, Pattern,
        TypedHandler, switchboard::get_instruments_pattern, typed_handler::ShareableMessageHandler,
    },
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::{DurationNanos, Params, UUID4, UnixNanos, WeakCell};
use nautilus_execution::{
    client::core::ExecutionClientCore,
    engine::netting_position_id,
    matching_engine::{
        OrderMatchingEngine,
        inflight::InflightOrders,
        liquidation::{LiquidationPlan, LiquidationRatio, is_liquidation_order},
        orders::{MatchingOrders, OtoCommand},
    },
    models::{fee::FeeModelHandle, fill::FillModelHandle, latency::LatencyModel},
};
use nautilus_model::{
    accounts::AccountAny,
    data::{
        Bar, InstrumentClose, InstrumentStatus, MarkPriceUpdate, OrderBookDeltas, OrderBookDepth,
        QuoteTick, TradeTick,
    },
    enums::{AccountType, BookType, OmsType, OptionPremiumStyle, PriceType, TriggerType},
    events::{
        AccountState, OrderCancelDenied, OrderCanceled, OrderEventAny, OrderFilled,
        OrderModifyDenied, OrderRejected, PositionEvent,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, Venue,
        parse_generic_spread_id_legs,
    },
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
    orders::{Order, OrderAny},
    position::Position,
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, MarginBalance, Money, Price},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::config::SandboxExecutionClientConfig;

// Bounds retained state for quote-only instruments that expire without event-driven cleanup
const EXPIRED_ENGINE_SWEEP_INTERVAL: DurationNanos = DurationNanos::from_mins(1);
const NO_LAST_PRICE: &str = "none";
const STALE_LAST_PRICE_PREFIX: &str = "stale:";

/// A sandbox execution client for paper trading against live market data.
///
/// The `SandboxExecutionClient` simulates order execution using the `OrderMatchingEngine`
/// to match orders against market data. This enables strategy testing in real-time
/// without actual order execution on exchanges.
///
/// After restoring an open stop, the client waits for a live book update before replaying
/// cached quotes or trades for that instrument. Market orders can be rejected until live
/// liquidity arrives. An orderly stop saves the last price used by open stops for recovery.
///
/// Order status reports use cached orders with a venue order ID for this account and venue.
/// Full-history requests include retained closed orders.
pub struct SandboxExecutionClient {
    core: RefCell<ExecutionClientCore>,
    factory: OrderEventFactory,
    config: SandboxExecutionClientConfig,
    clock: Rc<RefCell<dyn Clock>>,
    cache: Rc<RefCell<Cache>>,
    inner: Rc<RefCell<SandboxInner>>,
    instrument_subscription: Option<InstrumentSubscription>,
    handlers: RefCell<Option<RegisteredHandlers>>,
    applied_fill_subscription: Option<AppliedFillSubscription>,
    /// Set by `reset`, so the next `connect` reports the starting balances whatever account
    /// the shared cache still holds.
    reset_pending: Cell<bool>,
}

struct RegisteredHandlers {
    deltas_pattern: MStr<Pattern>,
    deltas_handler: TypedHandler<OrderBookDeltas>,
    depth_pattern: MStr<Pattern>,
    depth_handler: TypedHandler<OrderBookDepth>,
    quote_pattern: MStr<Pattern>,
    quote_handler: TypedHandler<QuoteTick>,
    trade_pattern: MStr<Pattern>,
    trade_handler: TypedHandler<TradeTick>,
    bar_pattern: MStr<Pattern>,
    bar_handler: TypedHandler<Bar>,
    status_pattern: MStr<Pattern>,
    status_handler: ShareableMessageHandler,
    close_pattern: MStr<Pattern>,
    close_handler: ShareableMessageHandler,
    position_pattern: MStr<Pattern>,
    position_handler: TypedHandler<PositionEvent>,
    liquidation: Option<LiquidationHandlers>,
}

struct LiquidationHandlers {
    mark_price_pattern: MStr<Pattern>,
    mark_price_handler: TypedHandler<MarkPriceUpdate>,
    account_pattern: MStr<Pattern>,
    account_handler: TypedHandler<AccountState>,
    applied_handler: TypedHandler<OrderEventAny>,
    declined_handler: TypedHandler<OrderEventAny>,
}

// The execution engine publishes each fill on one of these
const APPLIED_FILLS: &str = "events.order.*";
const DECLINED_FILLS: &str = "events.order_fill_declined.*";

/// The sum of each account's own signed fills in a position, for every position ID in use.
///
/// The cache shows a whole position as held by one account, even when fills of another account
/// joined, closed, or flipped it. Such a position keeps an entry for each account until all of them
/// have closed what they filled.
type PositionShares = AHashMap<PositionId, AHashMap<AccountId, Decimal>>;

/// Keeps track of fills as the execution engine applies or declines them.
///
/// Held for the life of the client, as fills in flight at `stop` are applied after it.
struct AppliedFillSubscription {
    bus: Weak<RefCell<MessageBus>>,
    applied_handler: TypedHandler<OrderEventAny>,
    declined_handler: TypedHandler<OrderEventAny>,
}

impl AppliedFillSubscription {
    fn new(
        unapplied_fills: Rc<RefCell<AHashSet<UUID4>>>,
        position_shares: Rc<RefCell<PositionShares>>,
        cache: Rc<RefCell<Cache>>,
    ) -> Self {
        let applied_handler = {
            let unapplied_fills = unapplied_fills.clone();
            TypedHandler::from(move |event: &OrderEventAny| {
                if let OrderEventAny::Filled(fill) = event {
                    unapplied_fills.borrow_mut().remove(&fill.event_id);
                    add_to_shares(&mut position_shares.borrow_mut(), &cache.borrow(), fill);
                }
            })
        };
        let declined_handler = TypedHandler::from(move |event: &OrderEventAny| {
            if let OrderEventAny::Filled(fill) = event {
                unapplied_fills.borrow_mut().remove(&fill.event_id);
            }
        });

        msgbus::subscribe_order_events(APPLIED_FILLS.into(), applied_handler.clone(), Some(10));
        msgbus::subscribe_order_events(DECLINED_FILLS.into(), declined_handler.clone(), Some(10));

        Self {
            bus: Rc::downgrade(&msgbus::get_message_bus()),
            applied_handler,
            declined_handler,
        }
    }
}

impl Drop for AppliedFillSubscription {
    fn drop(&mut self) {
        // The bus can already be gone when its thread exits
        if self.bus.upgrade().is_some() {
            msgbus::unsubscribe_order_events(APPLIED_FILLS.into(), &self.applied_handler);
            msgbus::unsubscribe_order_events(DECLINED_FILLS.into(), &self.declined_handler);
        }
    }
}

impl Debug for SandboxExecutionClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(SandboxExecutionClient))
            .field("venue", &self.config.venue)
            .field("account_id", &self.core.borrow().account_id)
            .field(
                "session_established",
                &self.core.borrow().session_established(),
            )
            .field(
                "matching_engines",
                &self.inner.borrow().matching_engines.len(),
            )
            .finish()
    }
}

impl SandboxExecutionClient {
    /// Creates a new [`SandboxExecutionClient`] with an explicitly configured fee model.
    ///
    /// The fee model is resolved once and shared across all matching engines for
    /// this account, ensuring model state is shared within the account and isolated
    /// across accounts.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration is invalid or `config.fee_model` is `None`.
    /// A deliberate fee choice, including an explicit zero-fee model, is required.
    pub fn new(
        core: ExecutionClientCore,
        config: SandboxExecutionClientConfig,
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
    ) -> anyhow::Result<Self> {
        config.validate()?;

        let fee_model = config.fee_model.clone().map(FeeModelHandle::from).ok_or_else(|| {
            anyhow::anyhow!(
                "SandboxExecutionClientConfig requires an explicit fee_model, including an explicit zero-fee model"
            )
        })?;

        Self::new_with_fee_model(core, config, clock, cache, fee_model)
    }

    /// Creates a sandbox execution client with a runtime fee model.
    ///
    /// The supplied model takes precedence over `config.fee_model` and is shared
    /// across all matching engines for this client.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration is invalid.
    pub fn new_with_fee_model(
        core: ExecutionClientCore,
        config: SandboxExecutionClientConfig,
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
        fee_model: FeeModelHandle,
    ) -> anyhow::Result<Self> {
        config.validate()?;

        let mut balances = AHashMap::new();
        for money in &config.starting_balances {
            balances.insert(money.currency.code.to_string(), *money);
        }

        let fill_model = config
            .fill_model
            .clone()
            .map_or_default(FillModelHandle::from);

        let liquidation_ratio = (config.liquidation_enabled
            && config.account_type == AccountType::Margin
            && !config.frozen_account)
            .then(|| LiquidationRatio::new(config.liquidation_trigger_ratio))
            .transpose()?;

        let inner = Rc::new_cyclic(|weak: &std::rc::Weak<RefCell<SandboxInner>>| {
            RefCell::new(SandboxInner {
                clock: clock.clone(),
                cache: cache.clone(),
                config: config.clone(),
                fill_model,
                fee_model,
                matching_engines: AHashMap::new(),
                awaiting_market_data: AHashSet::new(),
                next_engine_raw_id: 0,
                balances,
                event_handler: None,
                inbound_queue: BinaryHeap::new(),
                inflight_orders: InflightOrders::default(),
                matching_orders: MatchingOrders::default(),
                inbound_seq: 0,
                liquidation_ratio,
                accepted_data: new_accepted_data(),
                liquidation_attempts: AHashMap::new(),
                stale_books: AHashMap::new(),
                position_shares: Rc::default(),
                liquidation_issues: Vec::new(),
                unapplied_fills: Rc::default(),
                client_id: core.client_id,
                account_id: core.account_id,
                self_weak: WeakCell::from(weak.clone()),
            })
        });

        let factory = OrderEventFactory::new(
            core.trader_id,
            core.account_id,
            core.account_type,
            core.base_currency,
        );

        Ok(Self {
            core: RefCell::new(core),
            factory,
            config,
            clock,
            cache,
            inner,
            instrument_subscription: None,
            handlers: RefCell::new(None),
            applied_fill_subscription: None,
            reset_pending: Cell::new(false),
        })
    }

    /// Returns a reference to the configuration.
    #[must_use]
    pub const fn config(&self) -> &SandboxExecutionClientConfig {
        &self.config
    }

    /// Returns the number of active matching engines.
    #[must_use]
    pub fn matching_engine_count(&self) -> usize {
        self.inner.borrow().matching_engines.len()
    }

    fn dispatch_order_event(&self, event: OrderEventAny) {
        self.inner.borrow().dispatch_order_event(event);
    }

    fn register_message_handlers(&self) {
        if self.handlers.borrow().is_some() {
            log::warn!("Sandbox message handlers already registered");
            return;
        }

        let inner_weak = WeakCell::from(Rc::downgrade(&self.inner));
        let venue = self.config.venue;

        let deltas_handler = {
            let inner = inner_weak.clone();
            TypedHandler::from(move |deltas: &OrderBookDeltas| {
                if deltas.instrument_id.venue == venue
                    && let Some(inner_rc) = inner.upgrade()
                {
                    SandboxInner::on_order_book_deltas(&inner_rc, deltas);
                }
            })
        };

        let depth_handler = {
            let inner = inner_weak.clone();
            TypedHandler::from(move |depth: &OrderBookDepth| {
                SandboxInner::on_order_book_depth(&inner, venue, depth);
            })
        };

        let quote_handler = {
            let inner = inner_weak.clone();
            TypedHandler::from(move |quote: &QuoteTick| {
                if quote.instrument_id.venue == venue
                    && let Some(inner_rc) = inner.upgrade()
                {
                    SandboxInner::on_quote_tick(&inner_rc, quote);
                }
            })
        };

        let trade_handler = {
            let inner = inner_weak.clone();
            TypedHandler::from(move |trade: &TradeTick| {
                if trade.instrument_id.venue == venue
                    && let Some(inner_rc) = inner.upgrade()
                {
                    SandboxInner::on_trade_tick(&inner_rc, trade);
                }
            })
        };

        // Bar topics include the bar type, so filter by venue in the handler
        let bar_handler = {
            let inner = inner_weak.clone();
            TypedHandler::from(move |bar: &Bar| {
                if bar.bar_type.instrument_id().venue == venue
                    && let Some(inner_rc) = inner.upgrade()
                {
                    SandboxInner::on_bar(&inner_rc, bar);
                }
            })
        };

        let status_handler = {
            let inner = inner_weak.clone();
            ShareableMessageHandler::from_typed(move |status: &InstrumentStatus| {
                if status.instrument_id.venue == venue
                    && let Some(inner_rc) = inner.upgrade()
                {
                    SandboxInner::on_instrument_status(&inner_rc, status);
                }
            })
        };

        let close_handler = {
            let inner = inner_weak.clone();
            ShareableMessageHandler::from_typed(move |close: &InstrumentClose| {
                if close.instrument_id.venue == venue
                    && let Some(inner_rc) = inner.upgrade()
                {
                    SandboxInner::on_instrument_close(&inner_rc, close);
                }
            })
        };

        let position_handler = {
            let inner = inner_weak.clone();
            TypedHandler::from(move |event: &PositionEvent| {
                if let Some(inner_rc) = inner.upgrade() {
                    SandboxInner::on_position_event(&inner_rc, event);
                }
            })
        };

        let deltas_pattern: MStr<Pattern> = format!("data.book.deltas.{venue}.*").into();
        let depth_pattern: MStr<Pattern> = format!("data.book.depth.{venue}.*").into();
        let quote_pattern: MStr<Pattern> = format!("data.quotes.{venue}.*").into();
        let trade_pattern: MStr<Pattern> = format!("data.trades.{venue}.*").into();
        let bar_pattern: MStr<Pattern> = "data.bars.*".into();
        let status_pattern: MStr<Pattern> = format!("data.status.{venue}.*").into();
        let close_pattern: MStr<Pattern> = format!("data.close.{venue}.*").into();
        let position_pattern: MStr<Pattern> = "events.position.*".into();

        msgbus::subscribe_book_deltas(deltas_pattern, deltas_handler.clone(), Some(10));
        msgbus::subscribe_book_depth(depth_pattern, depth_handler.clone(), Some(10));
        msgbus::subscribe_quotes(quote_pattern, quote_handler.clone(), Some(10));
        msgbus::subscribe_trades(trade_pattern, trade_handler.clone(), Some(10));
        msgbus::subscribe_bars(bar_pattern, bar_handler.clone(), Some(10));
        msgbus::subscribe_any(status_pattern, status_handler.clone(), Some(10));
        msgbus::subscribe_instrument_close(close_pattern, close_handler.clone(), Some(10));
        msgbus::subscribe_position_events(position_pattern, position_handler.clone(), Some(10));

        let liquidation = self.inner.borrow().liquidation_ratio.is_some().then(|| {
            let mark_price_pattern: MStr<Pattern> = format!("data.mark_prices.{venue}.*").into();
            let account_pattern: MStr<Pattern> =
                format!("events.account.{}", self.core.borrow().account_id).into();

            let mark_price_handler = {
                let inner = inner_weak.clone();
                TypedHandler::from(move |mark: &MarkPriceUpdate| {
                    if let Some(inner_rc) = inner.upgrade() {
                        SandboxInner::on_mark_price(&inner_rc, mark);
                    }
                })
            };

            let account_handler = {
                let inner = inner_weak.clone();
                TypedHandler::from(move |_: &AccountState| {
                    if let Some(inner_rc) = inner.upgrade() {
                        SandboxInner::on_account_state(&inner_rc);
                    }
                })
            };

            // Runs after `AppliedFillSubscription`, which has a higher priority
            let applied_handler = {
                let inner = inner_weak.clone();
                TypedHandler::from(move |event: &OrderEventAny| {
                    if let OrderEventAny::Filled(fill) = event
                        && let Some(inner_rc) = inner.upgrade()
                    {
                        SandboxInner::on_fill_applied(&inner_rc, fill);
                    }
                })
            };

            // A declined fill changes no account, so no account state follows it
            let declined_handler = {
                let inner = inner_weak.clone();
                TypedHandler::from(move |event: &OrderEventAny| {
                    if let OrderEventAny::Filled(fill) = event
                        && let Some(inner_rc) = inner.upgrade()
                    {
                        SandboxInner::on_fill_declined(&inner_rc, fill);
                        SandboxInner::on_account_state(&inner_rc);
                    }
                })
            };

            msgbus::subscribe_order_events(APPLIED_FILLS.into(), applied_handler.clone(), Some(5));
            msgbus::subscribe_order_events(
                DECLINED_FILLS.into(),
                declined_handler.clone(),
                Some(5),
            );
            msgbus::subscribe_mark_prices(mark_price_pattern, mark_price_handler.clone(), Some(10));
            msgbus::subscribe_account_state(account_pattern, account_handler.clone(), Some(10));

            LiquidationHandlers {
                mark_price_pattern,
                mark_price_handler,
                account_pattern,
                account_handler,
                applied_handler,
                declined_handler,
            }
        });

        *self.handlers.borrow_mut() = Some(RegisteredHandlers {
            deltas_pattern,
            deltas_handler,
            depth_pattern,
            depth_handler,
            quote_pattern,
            quote_handler,
            trade_pattern,
            trade_handler,
            bar_pattern,
            bar_handler,
            status_pattern,
            status_handler,
            close_pattern,
            close_handler,
            position_pattern,
            position_handler,
            liquidation,
        });

        log::debug!(
            "Sandbox registered message handlers for venue={}",
            self.config.venue
        );
    }

    fn deregister_message_handlers(&self) {
        if let Some(handlers) = self.handlers.borrow_mut().take() {
            msgbus::unsubscribe_book_deltas(handlers.deltas_pattern, &handlers.deltas_handler);
            msgbus::unsubscribe_book_depth(handlers.depth_pattern, &handlers.depth_handler);
            msgbus::unsubscribe_quotes(handlers.quote_pattern, &handlers.quote_handler);
            msgbus::unsubscribe_trades(handlers.trade_pattern, &handlers.trade_handler);
            msgbus::unsubscribe_bars(handlers.bar_pattern, &handlers.bar_handler);
            msgbus::unsubscribe_any(handlers.status_pattern, &handlers.status_handler);
            msgbus::unsubscribe_instrument_close(handlers.close_pattern, &handlers.close_handler);
            msgbus::unsubscribe_position_events(
                handlers.position_pattern,
                &handlers.position_handler,
            );

            if let Some(handlers) = handlers.liquidation {
                msgbus::unsubscribe_mark_prices(
                    handlers.mark_price_pattern,
                    &handlers.mark_price_handler,
                );
                msgbus::unsubscribe_account_state(
                    handlers.account_pattern,
                    &handlers.account_handler,
                );
                msgbus::unsubscribe_order_events(APPLIED_FILLS.into(), &handlers.applied_handler);
                msgbus::unsubscribe_order_events(DECLINED_FILLS.into(), &handlers.declined_handler);
            }

            log::debug!(
                "Sandbox deregistered message handlers for venue={}",
                self.config.venue
            );
        }
    }

    fn expiry_sweep_timer_name(&self) -> String {
        format!("{}-sandbox-expiry-sweep", self.core.borrow().client_id)
    }

    fn register_expiry_sweep_timer(&self) {
        let inner_weak = WeakCell::from(Rc::downgrade(&self.inner));
        let callback: Rc<dyn Fn(TimeEvent)> = Rc::new(move |_event: TimeEvent| {
            let Some(inner_rc) = inner_weak.upgrade() else {
                return;
            };

            // The timer fires on the runner task, but a nested msgbus dispatch may already hold the
            // borrow; skipping is safe because the next interval retries.
            if let Ok(mut inner) = inner_rc.try_borrow_mut() {
                inner.sweep_expired_engines();
                inner.check_synchronous_fills();
            } else {
                log::debug!("Skipping sandbox expiry sweep due to active borrow");
            }
        });

        let name = self.expiry_sweep_timer_name();

        if let Err(e) = self.clock.borrow_mut().set_timer_ns(
            &name,
            EXPIRED_ENGINE_SWEEP_INTERVAL,
            None,
            None,
            Some(TimeEventCallback::from(callback)),
            None,
            None,
        ) {
            log::error!("Failed to register sandbox expiry sweep timer: {e}");
        }
    }

    fn cancel_expiry_sweep_timer(&self) {
        self.clock
            .borrow_mut()
            .cancel_timer(&self.expiry_sweep_timer_name());
    }

    fn cancel_inbound_alert(&self) {
        let client_id = self.core.borrow().client_id;
        self.clock
            .borrow_mut()
            .cancel_timer(&inbound_alert_name(client_id));
    }

    // Prefers the cached account, which holds the state restored from a durable cache
    // on restart, so fees, realized PnL and locked margin survive a reconnect. Margins
    // are included because applying an event replaces a margin account's margins.
    fn get_current_account_state(&self) -> (Vec<AccountBalance>, Vec<MarginBalance>) {
        let account_id = self.core.borrow().account_id;
        let cache = self.cache.borrow();

        let Some(account) = cache.account(&account_id) else {
            return (self.get_account_balances(), Vec::new());
        };

        let balances = reported_balances(&account);
        let margins = match &*account {
            AccountAny::Margin(margin) => margin
                .margins
                .values()
                .chain(margin.account_margins.values())
                .copied()
                .collect(),
            _ => Vec::new(),
        };

        (balances, margins)
    }

    fn sync_cached_account_config(&self) -> anyhow::Result<()> {
        let Some(mut account) = self.get_account() else {
            return Ok(());
        };

        account.set_calculate_account_state(!self.config.frozen_account);

        if let AccountAny::Margin(margin_account) = &mut account {
            if let Some(model) = &self.config.margin_model {
                margin_account.set_margin_model(model.clone().into());
            }

            margin_account.set_default_leverage(self.config.default_leverage);
            for (instrument_id, leverage) in &self.config.leverages {
                margin_account.set_leverage(*instrument_id, *leverage);
            }
        }

        self.cache.borrow_mut().update_account(&account)
    }

    /// Processes a quote tick through the matching engine.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument is not found in the cache.
    pub fn process_quote_tick(&self, quote: &QuoteTick) -> anyhow::Result<()> {
        SandboxInner::drain_inbound(&self.inner);
        self.cache.borrow().try_instrument(&quote.instrument_id)?;
        SandboxInner::on_quote_tick(&self.inner, quote);
        Ok(())
    }

    /// Processes a trade tick through the matching engine.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument is not found in the cache.
    pub fn process_trade_tick(&self, trade: &TradeTick) -> anyhow::Result<()> {
        SandboxInner::drain_inbound(&self.inner);

        if self.config.trade_execution {
            self.cache.borrow().try_instrument(&trade.instrument_id)?;
        }
        SandboxInner::on_trade_tick(&self.inner, trade);
        Ok(())
    }

    /// Processes a bar through the matching engine.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument is not found in the cache.
    pub fn process_bar(&self, bar: &Bar) -> anyhow::Result<()> {
        if bar.bar_type.spec().price_type == PriceType::Index {
            return Ok(());
        }

        SandboxInner::drain_inbound(&self.inner);

        if self.config.bar_execution {
            self.cache
                .borrow()
                .try_instrument(&bar.bar_type.instrument_id())?;
        }
        SandboxInner::on_bar(&self.inner, bar);
        Ok(())
    }

    /// Processes order book deltas through the matching engine.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument is not found in the cache.
    pub fn process_order_book_deltas(&self, deltas: &OrderBookDeltas) -> anyhow::Result<()> {
        SandboxInner::drain_inbound(&self.inner);

        let instrument_id = deltas.instrument_id;
        let instrument = self.cache.borrow().try_instrument(&instrument_id)?.clone();

        let mut inner = self.inner.borrow_mut();
        inner.ensure_matching_engine(&instrument);
        if let Some(engine) = inner.matching_engines.get_mut(&instrument_id) {
            engine.process_order_book_deltas(deltas)?;
        }

        inner.drain_oto_commands();
        inner.check_liquidation_after_book_update();
        Ok(())
    }

    /// Resets the matching engines and marks the client disconnected.
    ///
    /// The next connection restores the configured starting balances and clears margins.
    /// Cancel open orders before resetting this client in isolation. If open orders remain
    /// in this account's cache, reconnecting fails. Resetting the execution engine clears
    /// cached orders for all clients.
    pub fn reset(&self) {
        let mut inner = self.inner.borrow_mut();
        for engine in inner.matching_engines.values_mut() {
            engine.reset();
        }

        inner.awaiting_market_data.clear();
        inner.unapplied_fills.borrow_mut().clear();
        inner.accepted_data = new_accepted_data();
        inner.liquidation_attempts.clear();
        inner.stale_books.clear();
        inner.position_shares.borrow_mut().clear();
        inner.liquidation_issues.clear();

        inner.balances.clear();
        for money in &self.config.starting_balances {
            inner
                .balances
                .insert(money.currency.code.to_string(), *money);
        }

        inner.clear_inbound_queue();
        self.cancel_inbound_alert();
        self.reset_pending.set(true);
        self.core.borrow().clear_session_established();

        log::info!(
            "Sandbox execution client reset: venue={}",
            self.config.venue
        );
    }

    fn get_account_balances(&self) -> Vec<AccountBalance> {
        self.inner
            .borrow()
            .balances
            .values()
            .map(|money| AccountBalance::new(*money, Money::zero(money.currency), *money))
            .collect()
    }

    fn reset_account_state(&self, ts_event: UnixNanos) -> anyhow::Result<()> {
        self.ensure_reset_orders_cleared()?;
        let account_id = self.core.borrow().account_id;
        let mut balances = self.get_account_balances();

        {
            let cache = self.cache.borrow();
            if let Some(account) = cache.account_ref(&account_id) {
                let mut currencies: AHashSet<_> =
                    balances.iter().map(|balance| balance.currency).collect();
                let reservations = match &*account {
                    AccountAny::Cash(cash) => Some(cash.balances_locked.keys()),
                    AccountAny::Betting(betting) => Some(betting.balances_locked.keys()),
                    _ => None,
                };
                let reserved_currencies = reservations
                    .into_iter()
                    .flatten()
                    .map(|(_, currency)| *currency);

                let cached_balances = account.balances();

                // A balance-less snapshot with no margins preserves the existing margins
                let margin_currencies = match &*account {
                    AccountAny::Margin(margin)
                        if balances.is_empty() && cached_balances.is_empty() =>
                    {
                        Some(
                            margin
                                .margins
                                .values()
                                .chain(margin.account_margins.values()),
                        )
                    }
                    _ => None,
                };

                let margin_currencies = margin_currencies
                    .into_iter()
                    .flatten()
                    .map(|margin| margin.currency);

                // A reset can rewind the clock, so explicitly zero omitted currencies
                let currencies_to_reset = cached_balances
                    .into_keys()
                    .chain(reserved_currencies)
                    .chain(margin_currencies);

                for currency in currencies_to_reset {
                    if currencies.insert(currency) {
                        let zero = Money::zero(currency);
                        balances.push(AccountBalance::new(zero, zero, zero));
                    }
                }
            }
        }

        // A fresh simulated venue snapshot clears local reservations when applied
        let event_id = self.send_account_state(balances, Vec::new(), true, ts_event, None);
        let applied = self
            .cache
            .borrow()
            .account_ref(&account_id)
            .and_then(|account| account.last_event())
            .is_some_and(|event| event.event_id == event_id);
        anyhow::ensure!(
            applied,
            "Sandbox reset account state was not applied for {account_id}"
        );
        self.sync_cached_account_config()
    }

    fn send_account_state(
        &self,
        balances: Vec<AccountBalance>,
        margins: Vec<MarginBalance>,
        reported: bool,
        ts_event: UnixNanos,
        info: Option<Params>,
    ) -> UUID4 {
        let ts_init = self.clock.borrow().timestamp_ns();
        let state = self
            .factory
            .generate_account_state(balances, margins, reported, ts_event, ts_init, info);
        let endpoint = MessagingSwitchboard::portfolio_update_account();
        msgbus::send_account_state(endpoint, &state);
        state.event_id
    }

    fn ensure_reset_orders_cleared(&self) -> anyhow::Result<()> {
        let account_id = self.core.borrow().account_id;
        let has_open_orders = self.cache.borrow().has_orders_open(
            Some(&self.config.venue),
            None,
            None,
            Some(&account_id),
            None,
        );
        anyhow::ensure!(
            !has_open_orders,
            "Cannot reset Sandbox account {account_id} with open cached orders. Reset the execution engine to clear them"
        );
        Ok(())
    }

    fn get_order(&self, client_order_id: &ClientOrderId) -> anyhow::Result<OrderAny> {
        Ok(self.cache.borrow().try_order_owned(client_order_id)?)
    }
}

impl SandboxExecutionClient {
    fn subscribe_instruments(&mut self) {
        if self.instrument_subscription.is_some() {
            return;
        }

        let inner = Rc::clone(&self.inner);
        self.instrument_subscription = Some(InstrumentSubscription::new(
            get_instruments_pattern(self.venue()),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                Self::apply_instrument(&inner, instrument.clone());
            }),
        ));
    }

    fn apply_instrument(inner: &RefCell<SandboxInner>, instrument: InstrumentAny) {
        let instrument_id = instrument.id();
        let mut inner = inner.borrow_mut();
        if let Some(engine) = inner.matching_engines.get_mut(&instrument_id)
            && let Err(e) = engine.update_instrument(instrument)
        {
            log::error!("Failed to update instrument {instrument_id} in sandbox engine: {e}");
        }

        inner.drain_oto_commands();
    }
}

#[async_trait(?Send)]
impl ExecutionClient for SandboxExecutionClient {
    fn is_connected(&self) -> bool {
        self.core.borrow().session_established()
    }

    fn client_id(&self) -> ClientId {
        self.core.borrow().client_id
    }

    fn account_id(&self) -> AccountId {
        self.core.borrow().account_id
    }

    fn venue(&self) -> Venue {
        self.core.borrow().venue
    }

    fn oms_type(&self) -> OmsType {
        self.config.oms_type
    }

    // Position reports are always empty, so an absent report is not evidence of a flat position
    fn provides_bulk_position_coverage(&self, _instrument_id: InstrumentId) -> bool {
        false
    }

    fn settles_contract_expirations(&self) -> bool {
        true
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        Self::apply_instrument(&self.inner, instrument);
    }

    fn get_account(&self) -> Option<AccountAny> {
        let account_id = self.core.borrow().account_id;
        self.cache.borrow().account_owned(&account_id)
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        Self::reset(self);
        Ok(())
    }

    fn generate_account_state(
        &self,
        balances: Vec<AccountBalance>,
        margins: Vec<MarginBalance>,
        reported: bool,
        ts_event: UnixNanos,
        info: Option<Params>,
    ) -> anyhow::Result<()> {
        self.send_account_state(balances, margins, reported, ts_event, info);
        self.sync_cached_account_config()
    }

    fn start(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.core.borrow().is_started() {
            return Ok(());
        }

        if self.reset_pending.get() {
            self.ensure_reset_orders_cleared()?;
        }

        let unapplied_fills = {
            let inner = self.inner.borrow();
            inner.liquidation_ratio.is_some().then(|| {
                inner.add_open_position_shares();
                self.applied_fill_subscription.get_or_insert_with(|| {
                    AppliedFillSubscription::new(
                        inner.unapplied_fills.clone(),
                        inner.position_shares.clone(),
                        self.cache.clone(),
                    )
                });
                inner.unapplied_fills.clone()
            })
        };

        if let Some(sender) = try_get_exec_event_sender() {
            let handler: Rc<dyn Fn(OrderEventAny)> = Rc::new(move |event: OrderEventAny| {
                if let Some(unapplied_fills) = &unapplied_fills
                    && let OrderEventAny::Filled(fill) = &event
                {
                    unapplied_fills.borrow_mut().insert(fill.event_id);
                }

                if let Err(e) = sender.send(ExecutionEvent::Order(event)) {
                    log::warn!("Failed to send order event: {e}");
                }
            });
            let mut inner = self.inner.borrow_mut();
            inner.event_handler = Some(handler.clone());
            for engine in inner.matching_engines.values_mut() {
                engine.set_event_handler(handler.clone());
            }
        }

        {
            let mut inner = self.inner.borrow_mut();
            inner.load_open_orders();
            inner.await_new_market_data();
        }

        self.register_message_handlers();
        self.register_expiry_sweep_timer();

        self.core.borrow().set_started();
        let core = self.core.borrow();
        log::info!(
            "Sandbox execution client started: venue={}, account_id={}, oms_type={:?}, account_type={:?}",
            self.config.venue,
            core.account_id,
            self.config.oms_type,
            self.config.account_type,
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        if self.core.borrow().is_stopped() {
            return Ok(());
        }

        self.deregister_message_handlers();
        self.cancel_expiry_sweep_timer();
        self.cancel_inbound_alert();

        // Command outcomes take the execution channel, so the engine stopping
        // this client processes them once its own borrow is released. Without a runner sender they
        // would dispatch synchronously into an engine `ExecutionEngine::stop` still holds mutably,
        // which is unsupported
        {
            let mut inner = self.inner.borrow_mut();
            let discarded = inner.take_inbound_queue();
            inner.refuse_discarded(discarded);
            inner.checkpoint_last_prices();
        }

        self.core.borrow().set_stopped();
        self.core.borrow().clear_session_established();
        log::info!(
            "Sandbox execution client stopped: venue={}",
            self.config.venue
        );
        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.core.borrow().session_established() {
            return Ok(());
        }

        let ts_event = self.clock.borrow().timestamp_ns();

        if self.reset_pending.get() {
            self.reset_account_state(ts_event)?;
            self.reset_pending.set(false);
        } else {
            let (balances, margins) = self.get_current_account_state();
            self.generate_account_state(balances, margins, false, ts_event, None)?;
        }

        self.core.borrow().set_session_established();
        log::info!(
            "Sandbox execution client connected: venue={}",
            self.config.venue
        );
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        if !self.core.borrow().session_established() {
            return Ok(());
        }

        self.core.borrow().clear_session_established();
        log::info!(
            "Sandbox execution client disconnected: venue={}",
            self.config.venue
        );
        Ok(())
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        let order = self.get_order(&cmd.client_order_id)?;

        if order.is_closed() {
            log::warn!("Cannot submit closed order {}", order.client_order_id());
            return Ok(());
        }

        let ts_init = self.clock.borrow().timestamp_ns();
        let event = self.factory.generate_order_submitted(&order, ts_init);
        self.dispatch_order_event(event);

        let mut inner = self.inner.borrow_mut();
        if inner.config.latency_model.is_none() {
            inner.apply_submit_order(&cmd)?;
        } else {
            inner.defer_or_apply(TradingCommand::SubmitOrder(cmd));
        }
        inner.check_synchronous_fills();
        Ok(())
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        let ts_init = self.clock.borrow().timestamp_ns();

        let orders: Vec<OrderAny> = self
            .cache
            .borrow()
            .orders_for_ids(&cmd.order_list.client_order_ids, &cmd);

        for order in &orders {
            if order.is_closed() {
                log::warn!("Cannot submit closed order {}", order.client_order_id());
                continue;
            }

            let event = self.factory.generate_order_submitted(order, ts_init);
            self.dispatch_order_event(event);
        }

        let mut inner = self.inner.borrow_mut();
        if inner.config.latency_model.is_none() {
            let _ = inner.apply_submit_order_list(&cmd);
        } else {
            inner.defer_or_apply(TradingCommand::SubmitOrderList(cmd));
        }
        inner.check_synchronous_fills();
        Ok(())
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        let mut inner = self.inner.borrow_mut();
        if inner.config.latency_model.is_none() {
            inner.apply_modify_order(&cmd);
        } else {
            inner.defer_or_apply(TradingCommand::ModifyOrder(cmd));
        }
        inner.check_synchronous_fills();
        Ok(())
    }

    fn batch_modify_orders(&self, cmd: BatchModifyOrders) -> anyhow::Result<()> {
        let mut inner = self.inner.borrow_mut();
        if inner.config.latency_model.is_none() {
            inner.apply_batch_modify_orders(&cmd);
        } else {
            inner.defer_or_apply(TradingCommand::ModifyOrders(cmd));
        }
        inner.check_synchronous_fills();
        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        let mut inner = self.inner.borrow_mut();
        if inner.config.latency_model.is_none() {
            inner.apply_cancel_order(&cmd);
        } else {
            inner.defer_or_apply(TradingCommand::CancelOrder(cmd));
        }
        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        let mut inner = self.inner.borrow_mut();
        if inner.config.latency_model.is_none() {
            inner.apply_cancel_all_orders(&cmd);
        } else {
            inner.defer_or_apply(TradingCommand::CancelAllOrders(cmd));
        }
        Ok(())
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        let mut inner = self.inner.borrow_mut();
        if inner.config.latency_model.is_none() {
            inner.apply_batch_cancel_orders(&cmd);
        } else {
            inner.defer_or_apply(TradingCommand::CancelOrders(cmd));
        }
        Ok(())
    }

    fn query_account(&self, _cmd: QueryAccount) -> anyhow::Result<()> {
        let (balances, margins) = self.get_current_account_state();
        let ts_event = self.clock.borrow().timestamp_ns();
        self.generate_account_state(balances, margins, false, ts_event, None)?;
        Ok(())
    }

    fn query_order(&self, _cmd: QueryOrder) -> anyhow::Result<()> {
        // Orders are tracked in the cache, no external query needed for sandbox
        Ok(())
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let cache = self.cache.borrow();

        let client_order_id = cmd.client_order_id.or_else(|| {
            cmd.venue_order_id
                .and_then(|id| cache.client_order_id(&id).copied())
        });

        let Some(order) = client_order_id.and_then(|id| cache.order(&id)) else {
            return Ok(None);
        };

        if order.account_id() != Some(self.core.borrow().account_id)
            || order.instrument_id().venue != self.config.venue
            || cmd
                .instrument_id
                .is_some_and(|id| id != order.instrument_id())
            || cmd
                .venue_order_id
                .is_some_and(|id| Some(id) != order.venue_order_id())
        {
            return Ok(None);
        }

        let ts_init = self.clock.borrow().timestamp_ns();
        Ok(order_status_report(&order, ts_init))
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let account_id = self.core.borrow().account_id;
        let ts_init = self.clock.borrow().timestamp_ns();
        let cache = self.cache.borrow();

        let reports = cache
            .orders_refs(
                Some(&self.config.venue),
                cmd.instrument_id.as_ref(),
                None,
                Some(&account_id),
                None,
            )
            .into_iter()
            .filter(|order| !cmd.open_only || order.is_open() || order.is_inflight())
            .filter(|order| {
                !order.is_closed()
                    || (cmd.start.is_none_or(|start| order.ts_last() >= start)
                        && cmd.end.is_none_or(|end| order.ts_last() <= end))
            })
            .filter_map(|order| order_status_report(&order, ts_init))
            .collect();

        Ok(reports)
    }

    async fn generate_fill_reports(
        &self,
        _cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        // Sandbox fills are tracked internally
        Ok(Vec::new())
    }

    async fn generate_position_status_reports(
        &self,
        _cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        // Sandbox positions are tracked internally
        Ok(Vec::new())
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        let ts_init = self.clock.borrow().timestamp_ns();
        generate_mass_status(self, lookback_mins, ts_init).await
    }
}

// The cache restores aggregate balances for cash and betting accounts without their
// per-instrument reservations. Report only locks backed by a reservation the portfolio can release.
fn reported_balances(account: &AccountAny) -> Vec<AccountBalance> {
    let balances = account.balances();
    let currencies = balances.keys().copied();
    let balances = match account {
        AccountAny::Cash(cash) => {
            let mut cash = cash.clone();
            for currency in currencies {
                cash.recalculate_balance(currency);
            }
            cash.base.balances
        }
        AccountAny::Betting(betting) => {
            let mut betting = betting.clone();
            for currency in currencies {
                betting.recalculate_balance(currency);
            }
            betting.base.balances
        }
        _ => balances,
    };
    balances.into_values().collect()
}

fn order_status_report(order: &OrderAny, ts_init: UnixNanos) -> Option<OrderStatusReport> {
    let mut report = order.to_order_status_report(None)?;
    report.ts_init = ts_init;
    report.venue_position_id = None;

    for event in order.events() {
        if let OrderEventAny::Canceled(event) = event {
            report.cancel_reason = event.reason.map(|reason| reason.to_string());
        }
    }

    Some(report)
}

// Wrapped in `Rc<RefCell<>>` so message handlers can hold weak references
struct SandboxInner {
    clock: Rc<RefCell<dyn Clock>>,
    cache: Rc<RefCell<Cache>>,
    config: SandboxExecutionClientConfig,
    fill_model: FillModelHandle,
    fee_model: FeeModelHandle,
    matching_engines: AHashMap<InstrumentId, OrderMatchingEngine>,
    awaiting_market_data: AHashSet<InstrumentId>,
    next_engine_raw_id: u32,
    balances: AHashMap<String, Money>,
    /// Forwards order events to the runner's execution channel once `start` finds a sender; shared
    /// with every matching engine this client owns.
    event_handler: Option<Rc<dyn Fn(OrderEventAny)>>,
    /// Inbound commands deferred by latency, ordered as a min-heap by due time.
    inbound_queue: BinaryHeap<DelayedCommand>,
    inflight_orders: InflightOrders,
    matching_orders: MatchingOrders,
    /// Monotonic sequence providing FIFO tie-breaking for deferred commands sharing a due time, so
    /// no queued command can be overtaken by one enqueued after it.
    inbound_seq: u64,
    /// The trigger ratio when liquidation is enabled for an account which is not frozen.
    liquidation_ratio: Option<LiquidationRatio>,
    /// The last mark prices, and quotes, trades, and bars valid for the matching engines, which value
    /// positions for liquidation. The shared cache also holds dropped, late, and requested data.
    accepted_data: Cache,
    /// The book at the last liquidation of each instrument which still has a position of the
    /// account. The instrument is liquidated again only once its book offers new liquidity.
    liquidation_attempts: AHashMap<InstrumentId, LiquidationAttempt>,
    /// The update count of each book which holds only cached data, or data from before a restart.
    /// Tracked only when liquidation is enabled.
    stale_books: AHashMap<InstrumentId, u64>,
    /// Shared with [`AppliedFillSubscription`] and tracked only when liquidation is enabled.
    position_shares: Rc<RefCell<PositionShares>>,
    /// What the last check could not evaluate, so each issue is logged once while it lasts.
    liquidation_issues: Vec<String>,
    /// Fills sent to the execution channel which the cached account does not reflect yet; shared
    /// with the event handler and tracked only when liquidation is enabled.
    unapplied_fills: Rc<RefCell<AHashSet<UUID4>>>,
    client_id: ClientId,
    account_id: AccountId,
    self_weak: WeakCell<Self>,
}

/// A [`TradingCommand`] deferred by inbound latency, ordered by `due_ns` then `seq` so the
/// `BinaryHeap` behaves as a min-heap for FIFO draining. Equality follows the same key.
#[derive(Debug)]
struct DelayedCommand {
    due_ns: UnixNanos,
    seq: u64,
    command: TradingCommand,
}

impl Ord for DelayedCommand {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .due_ns
            .cmp(&self.due_ns)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

impl PartialOrd for DelayedCommand {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for DelayedCommand {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for DelayedCommand {}

impl SandboxInner {
    fn load_open_orders(&mut self) {
        let venue = self.config.venue;
        let account_id = self.account_id;
        let mut open_orders: Vec<(OrderAny, AccountId)> = {
            let cache = self.cache.borrow();
            cache
                .orders_open(Some(&venue), None, None, Some(&account_id), None)
                .into_iter()
                .filter(|order| !order.is_emulated())
                .filter_map(|order| {
                    order
                        .account_id()
                        .map(|account_id| (order.clone(), account_id))
                })
                .collect()
        };

        open_orders.sort_by(|(a, _), (b, _)| {
            a.ts_init()
                .cmp(&b.ts_init())
                .then_with(|| a.client_order_id().cmp(&b.client_order_id()))
        });

        for (order, account_id) in open_orders {
            let instrument_id = order.instrument_id();
            let instrument = self.cache.borrow().instrument(&instrument_id).cloned();

            let Some(instrument) = instrument else {
                log::warn!(
                    "No instrument for {instrument_id} to restore open order {}",
                    order.client_order_id()
                );
                continue;
            };

            self.ensure_matching_engine(&instrument);

            if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
                let order_id = order.client_order_id();
                let restoring_stop =
                    order.trigger_type().is_some() && !engine.order_exists(order_id);
                engine.restore_open_order(&order, account_id);

                if restoring_stop
                    && engine.order_exists(order_id)
                    && engine.get_book().update_count == 0
                {
                    self.awaiting_market_data.insert(instrument_id);
                }
            }
        }

        self.restore_last_prices();
    }

    fn restore_last_prices(&mut self) {
        let cache = self.cache.borrow();

        for (instrument_id, engine) in &mut self.matching_engines {
            if engine.get_core().last.is_some() || !has_last_price_orders(engine) {
                continue;
            }

            let key = last_price_key(self.account_id, *instrument_id);
            let data = match cache.get(&key) {
                Ok(Some(data)) => data,
                Ok(_) => continue,
                Err(e) => {
                    log::warn!("Failed to read Sandbox last price for {instrument_id}: {e}");
                    continue;
                }
            };

            let Some((last, last_stale)) = decode_last_price(data) else {
                log::warn!("Ignoring invalid Sandbox last price for {instrument_id}");
                continue;
            };

            match last {
                Some(price) if price.precision != engine.instrument.price_precision() => {
                    log::warn!("Ignoring invalid Sandbox last price precision for {instrument_id}");
                }
                _ => engine.restore_last_price(last, last_stale),
            }
        }
    }

    fn checkpoint_last_prices(&self) {
        let mut cache = self.cache.borrow_mut();
        if !cache.has_backing() {
            return;
        }

        for (instrument_id, engine) in &self.matching_engines {
            if !has_last_price_orders(engine) {
                continue;
            }

            let key = last_price_key(self.account_id, *instrument_id);
            let (last, last_stale) = engine.last_price_state();
            let value = last.map_or_else(|| NO_LAST_PRICE.to_owned(), |price| price.to_string());

            let value = if last_stale {
                format!("{STALE_LAST_PRICE_PREFIX}{value}")
            } else {
                value
            };

            if let Err(e) = cache.add(&key, value.into()) {
                log::error!("Failed to checkpoint Sandbox last price for {instrument_id}: {e}");
            }
        }
    }

    fn ensure_matching_engine(&mut self, instrument: &InstrumentAny) {
        let instrument_id = instrument.id();

        if !self.matching_engines.contains_key(&instrument_id) {
            let engine_config = self.config.to_matching_engine_config();
            let fill_model = self.fill_model.clone();
            let fee_model = self.fee_model.clone();
            let raw_id = self.next_engine_raw_id;
            self.next_engine_raw_id = self.next_engine_raw_id.wrapping_add(1);

            let mut engine = OrderMatchingEngine::new(
                instrument.clone(),
                raw_id,
                fill_model,
                fee_model,
                self.config.book_type,
                self.config.oms_type,
                self.config.account_type,
                self.clock.clone(),
                self.cache.clone(),
                engine_config,
            );

            if let Some(handler) = &self.event_handler {
                engine.set_event_handler(handler.clone());
            }

            engine.set_inflight_orders(self.inflight_orders.clone());
            engine.set_matching_orders(self.matching_orders.clone());
            self.matching_engines.insert(instrument_id, engine);
        }
    }

    fn process_quote_tick(&mut self, quote: &QuoteTick) {
        let instrument_id = quote.instrument_id;

        let instrument = self.cache.borrow().instrument(&instrument_id).cloned();
        if let Some(instrument) = instrument {
            if !check_quote_or_drop("quote tick", quote, &instrument) {
                return;
            }

            self.ensure_matching_engine(&instrument);

            if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
                engine.process_quote_tick(quote);
            }
        }

        self.drain_oto_commands();
    }

    fn process_trade_tick(&mut self, trade: &TradeTick) {
        if !self.config.trade_execution {
            return;
        }

        let instrument_id = trade.instrument_id;

        let instrument = self.cache.borrow().instrument(&instrument_id).cloned();
        if let Some(instrument) = instrument {
            if !check_trade_or_drop("trade tick", trade, &instrument) {
                return;
            }

            self.ensure_matching_engine(&instrument);

            if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
                engine.process_trade_tick(trade);
            }
        }

        self.drain_oto_commands();
    }

    fn process_bar(&mut self, bar: &Bar) {
        if !self.config.bar_execution {
            return;
        }

        let instrument_id = bar.bar_type.instrument_id();

        let instrument = self.cache.borrow().instrument(&instrument_id).cloned();
        if let Some(instrument) = instrument {
            if !check_bar_or_drop("bar", bar, &instrument) {
                return;
            }

            self.ensure_matching_engine(&instrument);

            if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
                engine.process_bar(bar);
            }
        }

        self.drain_oto_commands();
    }

    fn process_order_book_deltas(&mut self, deltas: &OrderBookDeltas) {
        let instrument_id = deltas.instrument_id;

        let instrument = self.cache.borrow().instrument(&instrument_id).cloned();
        if let Some(instrument) = instrument {
            self.ensure_matching_engine(&instrument);

            if let Some(engine) = self.matching_engines.get_mut(&instrument_id)
                && let Err(e) = engine.process_order_book_deltas(deltas)
            {
                log::error!("Error processing order book deltas: {e}");
            }
        }

        self.drain_oto_commands();
    }

    fn process_order_book_depth(&mut self, depth: &OrderBookDepth) {
        let instrument_id = depth.instrument_id;

        let instrument = self.cache.borrow().instrument(&instrument_id).cloned();
        if let Some(instrument) = instrument {
            self.ensure_matching_engine(&instrument);

            if let Some(engine) = self.matching_engines.get_mut(&instrument_id)
                && let Err(e) = engine.process_order_book_depth(depth)
            {
                log::error!("Error processing order book depth: {e}");
            }
        }

        self.drain_oto_commands();
    }

    fn process_instrument_status(&mut self, status: &InstrumentStatus) {
        let instrument_id = status.instrument_id;

        if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
            engine.process_status(status.action);
            return;
        }

        let instrument = self.cache.borrow().instrument(&instrument_id).cloned();
        if let Some(instrument) = instrument {
            self.ensure_matching_engine(&instrument);

            if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
                engine.process_status(status.action);
            }
        } else {
            log::warn!(
                "Ignoring instrument status for {instrument_id}: instrument missing from cache",
            );
        }
    }

    fn process_instrument_close(&mut self, close: &InstrumentClose) {
        let instrument_id = close.instrument_id;

        // A delayed close belongs to an existing exposure lifecycle. Unlike an
        // instrument status update, it must not recreate execution state from
        // cache after rotation/unsubscribe; pending-settlement ownership stays
        // with the already-initialized matching engine.
        if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
            engine.process_instrument_close(*close);
            self.sync_expired_cleanup(instrument_id);
        } else {
            log::warn!(
                "Ignoring instrument close for {instrument_id}: no existing matching engine",
            );
        }

        self.drain_oto_commands();
    }

    fn is_expired_now(&self, instrument_id: InstrumentId) -> bool {
        let Some(engine) = self.matching_engines.get(&instrument_id) else {
            return false;
        };

        let now_ns = self.clock.borrow().timestamp_ns();
        engine
            .instrument
            .expiration_ns()
            .is_some_and(|ns| now_ns >= ns)
    }

    fn has_open_orders(&self, instrument_id: InstrumentId) -> bool {
        self.cache.borrow().has_orders_open(
            Some(&self.config.venue),
            Some(&instrument_id),
            None,
            None,
            None,
        )
    }

    fn sync_expired_cleanup(&mut self, instrument_id: InstrumentId) {
        if !self.is_expired_now(instrument_id) {
            return;
        }

        if self
            .matching_engines
            .get_mut(&instrument_id)
            .is_some_and(OrderMatchingEngine::has_pending_fills)
        {
            return;
        }

        let has_open_positions = self.cache.borrow().has_positions_open(
            Some(&self.config.venue),
            Some(&instrument_id),
            None,
            None,
            None,
        );

        if has_open_positions {
            return;
        }

        self.matching_engines.remove(&instrument_id);
        self.awaiting_market_data.remove(&instrument_id);
        self.stale_books.remove(&instrument_id);
        self.cache
            .borrow_mut()
            .purge_instrument_skip_order_guard(instrument_id);
    }

    fn sync_expired_cleanup_many(&mut self, instrument_ids: &[InstrumentId]) {
        for &instrument_id in instrument_ids {
            self.sync_expired_cleanup(instrument_id);
        }
    }

    // Retain open-order engines until terminal events apply, otherwise retry settlement
    // when a synchronous position callback could not borrow the sandbox.
    fn sweep_expired_engines(&mut self) {
        let expired_ids: Vec<InstrumentId> = self
            .matching_engines
            .keys()
            .copied()
            .filter(|instrument_id| {
                self.is_expired_now(*instrument_id) && !self.has_open_orders(*instrument_id)
            })
            .collect();

        let ts_now = self.clock.borrow().timestamp_ns();

        for instrument_id in expired_ids {
            if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
                engine.process_instrument_expiration(ts_now);
            }

            self.sync_expired_cleanup(instrument_id);
        }

        self.drain_oto_commands();
    }

    /// Routes a deferred [`TradingCommand`] to its venue-side apply helper.
    fn apply_trading_command(&mut self, cmd: &TradingCommand) -> anyhow::Result<()> {
        self.inflight_orders.remove(cmd);

        // Only a deferred command can overtake the submit that would have created the engine, so
        // build it here and let the venue raise the rejection.
        if matches!(
            cmd,
            TradingCommand::ModifyOrder(_)
                | TradingCommand::ModifyOrders(_)
                | TradingCommand::CancelOrder(_)
                | TradingCommand::CancelOrders(_)
        ) && !self.ensure_engine_for(cmd.instrument_id())
        {
            self.refuse_command(cmd, "No matching engine for instrument");
            return Ok(());
        }

        match cmd {
            TradingCommand::SubmitOrder(cmd) => self.apply_submit_order(cmd)?,
            TradingCommand::SubmitOrderList(cmd) => {
                // Only a deferred leg has an `OrderSubmitted` out that nothing else would resolve
                for order in self.apply_submit_order_list(cmd) {
                    self.reject_submit(&order, "No instrument for order");
                }
            }
            TradingCommand::ModifyOrder(cmd) => self.apply_modify_order(cmd),
            TradingCommand::ModifyOrders(cmd) => self.apply_batch_modify_orders(cmd),
            TradingCommand::CancelOrder(cmd) => self.apply_cancel_order(cmd),
            TradingCommand::CancelOrders(cmd) => self.apply_batch_cancel_orders(cmd),
            TradingCommand::CancelAllOrders(cmd) => self.apply_cancel_all_orders(cmd),
            TradingCommand::QueryOrder(_) | TradingCommand::QueryAccount(_) => {}
        }
        Ok(())
    }

    fn refuse_command(&self, command: &TradingCommand, reason: &str) {
        self.refuse_command_deduped(command, reason, &mut AHashSet::new());
    }

    fn refuse_command_deduped(
        &self,
        command: &TradingCommand,
        reason: &str,
        pending_denied: &mut AHashSet<(ClientOrderId, UUID4)>,
    ) {
        let ts_now = self.clock.borrow().timestamp_ns();
        let account_id = self.account_id;
        let reason = Ustr::from(reason);

        let reject_submit = |trader_id, strategy_id, instrument_id, client_order_id| {
            self.dispatch_order_event(OrderEventAny::Rejected(OrderRejected::new(
                trader_id,
                strategy_id,
                instrument_id,
                client_order_id,
                account_id,
                reason,
                UUID4::new(),
                ts_now,
                ts_now,
                false,
                false,
            )));
        };

        match command {
            TradingCommand::SubmitOrder(cmd) => reject_submit(
                cmd.trader_id,
                cmd.strategy_id,
                cmd.instrument_id,
                cmd.client_order_id,
            ),
            TradingCommand::SubmitOrderList(cmd) => {
                // Keyed per leg: the list's `instrument_id` is only representative
                let in_flight: Vec<(ClientOrderId, InstrumentId)> = self
                    .cache
                    .borrow()
                    .orders_for_ids(&cmd.order_list.client_order_ids, cmd)
                    .iter()
                    .filter(|order| !order.is_closed())
                    .map(|order| (order.client_order_id(), order.instrument_id()))
                    .collect();

                for (client_order_id, instrument_id) in in_flight {
                    reject_submit(
                        cmd.trader_id,
                        cmd.strategy_id,
                        instrument_id,
                        client_order_id,
                    );
                }
            }
            TradingCommand::ModifyOrder(cmd) => {
                if pending_denied.insert((cmd.client_order_id, cmd.command_id)) {
                    self.deny_modify(cmd, reason, ts_now);
                }
            }
            TradingCommand::ModifyOrders(cmd) => {
                for modify in &cmd.modifies {
                    if pending_denied.insert((modify.client_order_id, modify.command_id)) {
                        self.deny_modify(modify, reason, ts_now);
                    }
                }
            }
            TradingCommand::CancelOrder(cmd) => {
                if pending_denied.insert((cmd.client_order_id, cmd.command_id)) {
                    self.deny_cancel(cmd, reason, ts_now);
                }
            }
            TradingCommand::CancelOrders(cmd) => {
                for cancel in &cmd.cancels {
                    if pending_denied.insert((cancel.client_order_id, cancel.command_id)) {
                        self.deny_cancel(cancel, reason, ts_now);
                    }
                }
            }
            // Cancel-all carries no individual command IDs to deny
            TradingCommand::CancelAllOrders(_) => {}
            TradingCommand::QueryOrder(_) | TradingCommand::QueryAccount(_) => {}
        }
    }

    fn deny_modify(&self, cmd: &ModifyOrder, reason: Ustr, ts_now: UnixNanos) {
        let mut event = OrderModifyDenied::new(
            cmd.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.client_order_id,
            reason,
            UUID4::new(),
            ts_now,
            ts_now,
            cmd.venue_order_id,
            Some(self.account_id),
        );
        event.causation_id = Some(cmd.command_id);
        self.dispatch_order_event(OrderEventAny::ModifyDenied(event));
    }

    fn deny_cancel(&self, cmd: &CancelOrder, reason: Ustr, ts_now: UnixNanos) {
        let mut event = OrderCancelDenied::new(
            cmd.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.client_order_id,
            reason,
            UUID4::new(),
            ts_now,
            ts_now,
            cmd.venue_order_id,
            Some(self.account_id),
        );
        event.causation_id = Some(cmd.command_id);
        self.dispatch_order_event(OrderEventAny::CancelDenied(event));
    }

    fn dispatch_order_event(&self, event: OrderEventAny) {
        if let Some(handler) = &self.event_handler {
            handler(event);
        } else {
            msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
        }
    }

    /// Creates the matching engine from the cached instrument when it does not exist yet, so it can
    /// answer for an order it has never seen. Returns whether an engine now exists.
    fn ensure_engine_for(&mut self, instrument_id: InstrumentId) -> bool {
        if !self.matching_engines.contains_key(&instrument_id) {
            let instrument = self.cache.borrow().instrument(&instrument_id).cloned();
            let Some(instrument) = instrument else {
                log::warn!(
                    "Cannot process command for {instrument_id}: instrument missing from cache",
                );
                return false;
            };
            self.ensure_matching_engine(&instrument);
        }

        self.matching_engines.contains_key(&instrument_id)
    }

    fn apply_submit_order(&mut self, cmd: &SubmitOrder) -> anyhow::Result<()> {
        let mut order = self.cache.borrow().try_order_owned(&cmd.client_order_id)?;

        let instrument_id = order.instrument_id();
        let instrument = self.cache.borrow().try_instrument(&instrument_id)?.clone();

        if let Some(reason) = self.liquidation_conflict(&order) {
            self.reject_submit(&order, &reason);
            return Ok(());
        }

        self.ensure_matching_engine(&instrument);

        self.seed_cached_market_data(instrument_id);

        if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
            engine.process_order(&mut order, self.account_id);
            self.sync_expired_cleanup(instrument_id);
        }

        self.drain_oto_commands();
        Ok(())
    }

    /// Applies a submit-order-list command to the matching engines (venue-side), less the per-order
    /// `OrderSubmitted` dispatch kept by the client handler, returning the legs that could not
    /// reach a matching engine.
    fn apply_submit_order_list(&mut self, cmd: &SubmitOrderList) -> Vec<OrderAny> {
        let orders: Vec<OrderAny> = self
            .cache
            .borrow()
            .orders_for_ids(&cmd.order_list.client_order_ids, cmd);

        // Contingent orders depend on each other, so one conflict rejects the whole list
        let pending = || orders.iter().filter(|order| !order.is_closed());
        if let Some(reason) = pending().find_map(|order| self.liquidation_conflict(order)) {
            for order in pending() {
                self.reject_submit(order, &reason);
            }
            return Vec::new();
        }

        let mut cleanup_instrument_ids = Vec::new();
        let mut unresolved: Vec<OrderAny> = Vec::new();

        for order in &orders {
            if order.is_closed() {
                continue;
            }

            let instrument_id = order.instrument_id();
            if !cleanup_instrument_ids.contains(&instrument_id) {
                cleanup_instrument_ids.push(instrument_id);
            }
            let instrument = self.cache.borrow().instrument(&instrument_id).cloned();

            let Some(instrument) = instrument else {
                // Skipped per leg rather than failing the whole command: the legs that did reach
                // the venue are live orders.
                unresolved.push(order.clone());
                continue;
            };

            self.ensure_matching_engine(&instrument);

            self.seed_cached_market_data(instrument_id);

            if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
                let mut order_clone = order.clone();
                engine.process_order(&mut order_clone, self.account_id);
            }
        }

        if !cleanup_instrument_ids.is_empty() {
            self.sync_expired_cleanup_many(&cleanup_instrument_ids);
        }

        self.drain_oto_commands();
        unresolved
    }

    /// Returns why `order` would fill into a position of another account.
    fn liquidation_conflict(&self, order: &OrderAny) -> Option<String> {
        self.liquidation_ratio.as_ref()?;

        // A spread order fills into positions in its legs
        let instrument_id = order.instrument_id();
        let instrument_ids = parse_generic_spread_id_legs(&instrument_id).map_or_else(
            |_| vec![instrument_id],
            |legs| legs.into_iter().map(|(leg_id, _)| leg_id).collect(),
        );
        let strategy_id = order.strategy_id();
        let cache = self.cache.borrow();
        let assigned_position_id = cache.position_id(&order.client_order_id()).copied();
        let shares_position = !strategy_id.is_external()
            && cache.resolve_oms_type(strategy_id, Some(self.client_id)) == OmsType::Netting;

        for instrument_id in instrument_ids {
            if let Some(position) = cache
                .positions_open(None, Some(&instrument_id), None, None, None)
                .iter()
                .find(|position| {
                    position.account_id != self.account_id
                        && (assigned_position_id == Some(position.id)
                            || (shares_position
                                && position.id == netting_position_id(instrument_id, strategy_id)))
                        && !self.closes_own_share(order, position)
                })
            {
                return Some(format!(
                    "Liquidation does not support sharing position {} with account {}",
                    position.id, position.account_id,
                ));
            }
        }

        None
    }

    /// Returns why the cached positions do not show what the account holds.
    fn liquidation_refusal(&self, cache: &Cache) -> Option<String> {
        // Another client's fills in flight are unknown here, and it could close a position as well
        if cache.client_accounts().any(|(client_id, account_id)| {
            *account_id == self.account_id && *client_id != self.client_id
        }) {
            return Some(format!(
                "Liquidation is off for {}: another execution client uses the account",
                self.account_id,
            ));
        }

        let shares = self.position_shares.borrow();
        let shared_position_id = shares
            .iter()
            .filter(|(_, shares)| shares.len() > 1 && shares.contains_key(&self.account_id))
            .map(|(position_id, _)| position_id)
            .min();

        if let Some(position_id) = shared_position_id {
            return Some(format!(
                "Liquidation is off for {}: position {position_id} has fills from another account",
                self.account_id,
            ));
        }

        cache
            .positions_open(None, None, None, Some(&self.account_id), None)
            .iter()
            .filter_map(|position| cache.instrument(&position.instrument_id))
            .find_map(|instrument| {
                let settlement_currency = instrument.settlement_currency();
                let reason = if let Some(base_currency) = self.config.base_currency
                    && settlement_currency != base_currency
                {
                    format!("settles in {settlement_currency}, not {base_currency}")
                } else if instrument.premium_style() == Some(OptionPremiumStyle::FuturesStyle) {
                    // The sandbox keeps no variation ledger, so their equity is unknown
                    "is a futures-style option".to_string()
                } else {
                    return None;
                };
                Some(format!(
                    "Liquidation is off for {}: {} {reason}",
                    self.account_id,
                    instrument.id(),
                ))
            })
    }

    /// Returns whether `order` only closes what this account filled into a shared `position`.
    fn closes_own_share(&self, order: &OrderAny, position: &Position) -> bool {
        self.position_shares
            .borrow()
            .get(&position.id)
            .and_then(|shares| shares.get(&self.account_id))
            .is_some_and(|share| {
                order.instrument_id() == position.instrument_id
                    && order.is_sell() == share.is_sign_positive()
                    && order.quantity().as_decimal() <= share.abs()
            })
    }

    fn add_open_position_shares(&self) {
        let mut position_shares = self.position_shares.borrow_mut();
        let cache = self.cache.borrow();

        for position in cache.positions_open(None, None, None, None, None) {
            position_shares.entry(position.id).or_insert_with(|| {
                let mut shares = AHashMap::new();
                for fill in &position.events {
                    *shares.entry(fill.account_id).or_default() += signed_fill_qty(fill);
                }
                shares
            });
        }
    }

    /// Leaves out prices and books from before a restart until new market data arrives.
    fn await_new_market_data(&mut self) {
        if self.liquidation_ratio.is_none() {
            return;
        }

        self.accepted_data = new_accepted_data();
        self.stale_books = self
            .matching_engines
            .iter()
            .map(|(id, engine)| (*id, engine.get_book().update_count))
            .collect();
        self.liquidation_attempts = self
            .stale_books
            .iter()
            .map(|(id, count)| (*id, LiquidationAttempt::awaiting_update(*count)))
            .collect();
    }

    fn plan_liquidation(&mut self) -> Option<LiquidationPlan> {
        let ratio = self.liquidation_ratio.as_ref()?;

        let (plan, issues) = {
            let cache = self.cache.borrow();
            let account = cache.account(&self.account_id)?;
            let AccountAny::Margin(account) = &*account else {
                return None;
            };

            if let Some(reason) = self.liquidation_refusal(&cache) {
                (None, vec![reason])
            } else {
                match ratio.plan(&cache, &self.accepted_data, account) {
                    Ok(mut plan) => {
                        let skipped = std::mem::take(&mut plan.skipped);
                        (Some(plan), skipped)
                    }
                    Err(e) => (
                        None,
                        vec![format!(
                            "Cannot check liquidation for {}: {e}",
                            self.account_id
                        )],
                    ),
                }
            }
        };

        for issue in &issues {
            if !self.liquidation_issues.contains(issue) {
                log::warn!("{issue}");
            }
        }
        self.liquidation_issues = issues;
        plan
    }

    /// Returns the instruments of this venue in which the account has an open position.
    fn held_instrument_ids(&self) -> AHashSet<InstrumentId> {
        self.cache
            .borrow()
            .positions_open(
                Some(&self.config.venue),
                None,
                None,
                Some(&self.account_id),
                None,
            )
            .iter()
            .map(|position| position.instrument_id)
            .collect()
    }

    /// Allows another attempt in each instrument whose book offers new liquidity on a side which the
    /// account's positions close against.
    fn release_liquidation_attempts(&mut self) {
        let cache = self.cache.borrow();

        self.liquidation_attempts.retain(|instrument_id, attempt| {
            let Some(engine) = self.matching_engines.get(instrument_id) else {
                return true;
            };
            let book = engine.get_book();

            if book.update_count == attempt.update_count {
                return true;
            }

            let current = LiquidationAttempt::new(book);
            let has_new_liquidity = cache
                .positions_open(
                    None,
                    Some(instrument_id),
                    None,
                    Some(&self.account_id),
                    None,
                )
                .iter()
                .any(|position| current.adds_liquidity(attempt, position.is_long()));
            *attempt = current;
            !has_new_liquidity
        });
    }

    /// Closes the account's positions in each settlement currency which breaches the trigger ratio.
    ///
    /// Does nothing while own fills are in flight. An instrument where an earlier liquidation left
    /// a position open is tried again once its book offers new liquidity for the close.
    fn check_liquidation(&mut self) {
        if self.liquidation_ratio.is_none() {
            return;
        }

        // Before waiting for fills, as the next one can open a new position
        if !self.liquidation_attempts.is_empty() {
            let held = self.held_instrument_ids();
            self.liquidation_attempts.retain(|id, _| held.contains(id));
        }

        if !self.unapplied_fills.borrow().is_empty() {
            return;
        }

        self.release_liquidation_attempts();

        let Some(mut plan) = self.plan_liquidation() else {
            return;
        };

        if plan.triggers.is_empty() {
            return;
        }

        // A restored position has no matching engine before its first market data. It waits for that
        // data, as cached prices can be requested history.
        let held = self.held_instrument_ids();
        for &instrument_id in &held {
            self.ensure_engine_for(instrument_id);
        }

        let ts_now = self.clock.borrow().timestamp_ns();
        let account_id = self.account_id;
        let cancel_open_orders = self.config.liquidation_cancel_open_orders;
        let mut engines: Vec<_> = self
            .matching_engines
            .values_mut()
            .filter(|engine| {
                let instrument_id = engine.instrument.id();
                !self.liquidation_attempts.contains_key(&instrument_id)
                    && (held.contains(&instrument_id)
                        || (cancel_open_orders && !engine.get_open_orders().is_empty()))
            })
            .collect();
        engines.sort_unstable_by_key(|engine| engine.instrument.id());

        plan.triggers.retain(|trigger| {
            engines
                .iter()
                .any(|engine| engine.instrument.settlement_currency() == trigger.currency)
        });
        let currencies: Vec<_> = plan.triggers.iter().map(|t| t.currency).collect();

        plan.execute(&mut engines, ts_now, cancel_open_orders, Some(account_id));
        self.drain_oto_commands();

        // Synchronous dispatch has already applied the closing fills
        for instrument_id in self.held_instrument_ids() {
            if let Some(engine) = self.matching_engines.get(&instrument_id)
                && currencies.contains(&engine.instrument.settlement_currency())
            {
                self.liquidation_attempts
                    .entry(instrument_id)
                    .or_insert_with(|| LiquidationAttempt::new(engine.get_book()));
            }
        }
    }

    /// Checks for liquidation after a call which can fill orders when dispatch is synchronous, as
    /// the account updates it caused could not. On the execution channel they arrive after it.
    fn check_synchronous_fills(&mut self) {
        if self.event_handler.is_none() {
            self.check_liquidation();
        }
    }

    // Book updates do not move the valuation price, but can bring the liquidity a close needs
    fn check_liquidation_after_book_update(&mut self) {
        if self.event_handler.is_none() || !self.liquidation_attempts.is_empty() {
            self.check_liquidation();
        }
    }

    /// Returns whether data passes the filters of its matching engine and is not older than the
    /// last accepted update at `ts_accepted`, so it can value a position for liquidation.
    fn is_accepted(
        &self,
        instrument_id: InstrumentId,
        ts_event: UnixNanos,
        ts_accepted: Option<UnixNanos>,
        matches_precision: impl Fn(&InstrumentAny) -> bool,
    ) -> bool {
        if self.liquidation_ratio.is_none() || ts_accepted.is_some_and(|ts| ts_event < ts) {
            return false;
        }

        // The cache can hold a newer definition than the matching engine, and data must match both
        let is_engine_match = self
            .matching_engines
            .get(&instrument_id)
            .is_none_or(|engine| {
                let is_late =
                    engine.book_type == BookType::L1_MBP && ts_event < engine.get_book().ts_last;
                !is_late && matches_precision(&engine.instrument)
            });

        is_engine_match
            && self
                .cache
                .borrow()
                .instrument(&instrument_id)
                .is_some_and(matches_precision)
    }

    fn accept_mark_price(&mut self, mark: &MarkPriceUpdate) {
        let last = self.accepted_data.mark_price(&mark.instrument_id);
        if last.is_none_or(|last| mark.ts_event >= last.ts_event)
            && let Err(e) = self.accepted_data.add_mark_price(*mark)
        {
            log::error!("Failed to keep mark price for liquidation: {e}");
        }
    }

    fn accept_quote(&mut self, quote: &QuoteTick) {
        let last = self.accepted_data.quote(&quote.instrument_id);
        let ts_last = last.map(|last| last.ts_event);
        if self.is_accepted(quote.instrument_id, quote.ts_event, ts_last, |instrument| {
            quote_matches_instrument_precision(quote, instrument)
        }) && let Err(e) = self.accepted_data.add_quote(*quote)
        {
            log::error!("Failed to keep quote for liquidation: {e}");
        }
    }

    fn accept_trade(&mut self, trade: &TradeTick) {
        let last = self.accepted_data.trade(&trade.instrument_id);
        let ts_last = last.map(|last| last.ts_event);
        if self.is_accepted(trade.instrument_id, trade.ts_event, ts_last, |instrument| {
            trade_matches_instrument_precision(trade, instrument)
        }) && let Err(e) = self.accepted_data.add_trade(*trade)
        {
            log::error!("Failed to keep trade for liquidation: {e}");
        }
    }

    fn accept_bar(&mut self, bar: &Bar) {
        // The matching engine orders bars by `ts_init`, as `ts_event` can be the bar open, and the
        // cache drops late ones
        if self.is_accepted(
            bar.bar_type.instrument_id(),
            bar.ts_init,
            None,
            |instrument| bar_matches_instrument_precision(bar, instrument),
        ) && let Err(e) = self.accepted_data.add_bar(*bar)
        {
            log::error!("Failed to keep bar for liquidation: {e}");
        }
    }

    fn drain_oto_commands(&mut self) {
        while let Some(command) = self.matching_orders.pop_command() {
            let instrument_id = command.instrument_id();
            if self.ensure_engine_for(instrument_id) {
                if matches!(command, OtoCommand::Release { .. }) {
                    self.seed_cached_market_data(instrument_id);
                }

                if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
                    engine.process_oto_command(&command);
                }
            }

            if let OtoCommand::Release {
                parent_quantity: Some(quantity),
                parent_order_id,
                parent_instrument_id,
                ..
            } = command
                && let Some(engine) = self.matching_engines.get_mut(&parent_instrument_id)
            {
                engine.process_oto_resize(parent_order_id, quantity);
            }
        }
    }

    /// Rejects a single submitted order the venue could not accept.
    fn reject_submit(&self, order: &OrderAny, reason: &str) {
        let ts_now = self.clock.borrow().timestamp_ns();
        self.dispatch_order_event(OrderEventAny::Rejected(OrderRejected::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            self.account_id,
            Ustr::from(reason),
            UUID4::new(),
            ts_now,
            ts_now,
            false,
            false,
        )));
    }

    fn seed_cached_market_data(&mut self, instrument_id: InstrumentId) {
        let Some(engine) = self.matching_engines.get_mut(&instrument_id) else {
            return;
        };

        // Wait for live book data before replay can affect a recovered stop
        if self.awaiting_market_data.contains(&instrument_id) {
            if engine.get_book().update_count == 0 {
                return;
            }

            self.awaiting_market_data.remove(&instrument_id);
        }

        // Cached ticks initialize an empty engine; replay would replenish consumed liquidity
        if self.config.liquidity_consumption
            && (engine.get_book().update_count != 0 || engine.get_core().last.is_some())
        {
            return;
        }

        let (mut quote, mut trade) = {
            let cache = self.cache.borrow();
            (
                cache.quote(&instrument_id).copied(),
                cache.trade(&instrument_id).copied(),
            )
        };

        let update_count = engine.get_book().update_count;
        let mut is_stale = false;
        let mut is_held = false;

        // Cached data can be requested history. It must not replace live data, nor value or close a
        // position which the account already holds.
        if self.liquidation_ratio.is_some() {
            let stale_count = self.stale_books.get(&instrument_id).copied().unwrap_or(0);
            is_stale = update_count == stale_count;
            is_held = self.held_instrument_ids().contains(&instrument_id);

            if !is_stale {
                let live = &self.accepted_data;
                quote = quote.filter(|quote| live.quote(&instrument_id) == Some(quote));
                trade = trade.filter(|trade| live.trade(&instrument_id) == Some(trade));
            } else if !is_held {
                if let Some(quote) = &quote {
                    self.accept_quote(quote);
                }

                if let Some(trade) = &trade {
                    self.accept_trade(trade);
                }
            }
        }

        let Some(engine) = self.matching_engines.get_mut(&instrument_id) else {
            return;
        };

        if let Some(quote) = quote
            && check_quote_or_drop("cached quote tick", &quote, &engine.instrument)
        {
            engine.process_quote_tick(&quote);
        }

        if self.config.trade_execution
            && let Some(trade) = trade
            && check_trade_or_drop("cached trade tick", &trade, &engine.instrument)
        {
            engine.process_trade_tick(&trade);
        }

        if is_stale {
            let update_count = engine.get_book().update_count;
            self.stale_books.insert(instrument_id, update_count);

            if is_held {
                self.liquidation_attempts.insert(
                    instrument_id,
                    LiquidationAttempt::awaiting_update(update_count),
                );
            }
        }
    }

    fn apply_modify_order(&mut self, cmd: &ModifyOrder) {
        let account_id = self.account_id;
        if let Some(engine) = self.matching_engines.get_mut(&cmd.instrument_id) {
            engine.process_modify(cmd, account_id);
        } else {
            let ts_now = self.clock.borrow().timestamp_ns();
            self.deny_modify(cmd, "No matching engine for instrument".into(), ts_now);
        }

        self.drain_oto_commands();
    }

    fn apply_batch_modify_orders(&mut self, cmd: &BatchModifyOrders) {
        let account_id = self.account_id;
        if let Some(engine) = self.matching_engines.get_mut(&cmd.instrument_id) {
            engine.process_batch_modify(cmd, account_id);
        } else {
            let ts_now = self.clock.borrow().timestamp_ns();
            for command in &cmd.modifies {
                self.deny_modify(command, "No matching engine for instrument".into(), ts_now);
            }
        }

        self.drain_oto_commands();
    }

    fn apply_cancel_order(&mut self, cmd: &CancelOrder) {
        let account_id = self.account_id;
        if let Some(engine) = self.matching_engines.get_mut(&cmd.instrument_id) {
            engine.process_cancel(cmd, account_id);
        } else {
            let ts_now = self.clock.borrow().timestamp_ns();
            self.deny_cancel(cmd, "No matching engine for instrument".into(), ts_now);
        }

        self.drain_oto_commands();
    }

    fn apply_cancel_all_orders(&mut self, cmd: &CancelAllOrders) {
        let instrument_id = cmd.instrument_id;
        if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
            engine.process_cancel_all(cmd, self.account_id);
        } else {
            log::debug!("No open orders to cancel for {instrument_id}: no matching engine");
        }

        self.drain_oto_commands();
    }

    fn apply_batch_cancel_orders(&mut self, cmd: &BatchCancelOrders) {
        let account_id = self.account_id;
        if let Some(engine) = self.matching_engines.get_mut(&cmd.instrument_id) {
            engine.process_batch_cancel(cmd, account_id);
        } else {
            let ts_now = self.clock.borrow().timestamp_ns();
            for command in &cmd.cancels {
                self.deny_cancel(command, "No matching engine for instrument".into(), ts_now);
            }
        }

        self.drain_oto_commands();
    }

    /// Enqueues a trading command to be applied after its inbound latency elapses, as backtest
    /// `generate_inflight_command` does, but keyed off arrival rather than `command.ts_init()`.
    fn enqueue(&mut self, command: TradingCommand, now_ns: UnixNanos, due_ns: UnixNanos) {
        let seq = self.inbound_seq;
        self.inbound_seq += 1;

        self.inflight_orders.insert(&command);
        self.inbound_queue.push(DelayedCommand {
            due_ns,
            seq,
            command,
        });

        self.arm_inbound_alert(now_ns);
    }

    /// Defers `command` by its inbound latency leg, or applies it inline when that leg is zero.
    ///
    /// A zero-leg command is still queued behind a head already due, so the two apply in
    /// `(due_ns, seq)` order.
    fn defer_or_apply(&mut self, command: TradingCommand) {
        let now_ns = self.clock.borrow().timestamp_ns();

        let leg_latency = match self.command_leg_latency(&command, now_ns) {
            Ok(latency) => latency,
            Err(e) => {
                let reason = format!("Latency model failed: {e:#}");
                log::error!("{reason}");
                self.refuse_command(&command, &reason);
                return;
            }
        };

        let Some(due_ns) = now_ns.checked_add(leg_latency) else {
            let reason = "Latency arrival timestamp exceeds u64 nanoseconds";
            log::error!("{reason}");
            self.refuse_command(&command, reason);
            return;
        };

        let head_is_due = self
            .inbound_queue
            .peek()
            .is_some_and(|delayed| delayed.due_ns <= now_ns);
        if head_is_due || leg_latency > DurationNanos::ZERO {
            self.enqueue(command, now_ns, due_ns);
            return;
        }

        if let Err(e) = self.apply_trading_command(&command) {
            log::error!("Error applying command: {e}");
            self.refuse_command(&command, "Command could not be applied at the venue");
        }
    }

    /// Returns the inbound latency leg for `command`, or zero when no model is set.
    fn command_leg_latency(
        &self,
        command: &TradingCommand,
        ts_now: UnixNanos,
    ) -> anyhow::Result<DurationNanos> {
        let Some(latency_model) = self.config.latency_model.as_ref() else {
            return Ok(DurationNanos::ZERO);
        };

        match command {
            TradingCommand::SubmitOrder(_) | TradingCommand::SubmitOrderList(_) => {
                latency_model.get_insert_latency(command, ts_now)
            }
            TradingCommand::ModifyOrder(_) | TradingCommand::ModifyOrders(_) => {
                latency_model.get_update_latency(command, ts_now)
            }
            TradingCommand::CancelOrder(_)
            | TradingCommand::CancelOrders(_)
            | TradingCommand::CancelAllOrders(_) => {
                latency_model.get_delete_latency(command, ts_now)
            }
            TradingCommand::QueryOrder(_) | TradingCommand::QueryAccount(_) => {
                Ok(DurationNanos::ZERO)
            }
        }
    }

    fn pop_due(&mut self, now_ns: UnixNanos) -> Option<DelayedCommand> {
        self.inbound_queue
            .peek()
            .is_some_and(|delayed| delayed.due_ns <= now_ns)
            .then(|| self.inbound_queue.pop().expect("peek returned Some"))
    }

    fn on_quote_tick(inner: &Rc<RefCell<Self>>, quote: &QuoteTick) {
        Self::drain_inbound(inner);
        let mut inner = inner.borrow_mut();
        inner.accept_quote(quote);
        inner.process_quote_tick(quote);
        inner.check_liquidation();
    }

    fn on_trade_tick(inner: &Rc<RefCell<Self>>, trade: &TradeTick) {
        Self::drain_inbound(inner);
        let mut inner = inner.borrow_mut();
        inner.accept_trade(trade);
        inner.process_trade_tick(trade);
        inner.check_liquidation();
    }

    fn on_bar(inner: &Rc<RefCell<Self>>, bar: &Bar) {
        if bar.bar_type.spec().price_type == PriceType::Index {
            return;
        }

        Self::drain_inbound(inner);
        let mut inner = inner.borrow_mut();
        inner.accept_bar(bar);
        inner.process_bar(bar);
        inner.check_liquidation();
    }

    fn on_order_book_deltas(inner: &Rc<RefCell<Self>>, deltas: &OrderBookDeltas) {
        Self::drain_inbound(inner);
        let mut inner = inner.borrow_mut();
        inner.process_order_book_deltas(deltas);
        inner.check_liquidation_after_book_update();
    }

    fn on_order_book_depth(inner: &WeakCell<Self>, venue: Venue, depth: &OrderBookDepth) {
        if depth.instrument_id.venue != venue {
            return;
        }

        let Some(inner_rc) = inner.upgrade() else {
            return;
        };

        Self::drain_inbound(&inner_rc);
        let mut inner = inner_rc.borrow_mut();
        inner.process_order_book_depth(depth);
        inner.check_liquidation_after_book_update();
    }

    fn on_mark_price(inner: &Rc<RefCell<Self>>, mark: &MarkPriceUpdate) {
        Self::drain_inbound(inner);

        let mut inner = inner.borrow_mut();
        inner.accept_mark_price(mark);
        inner.check_liquidation();
    }

    // The portfolio publishes the account once a fill is reflected in its positions and margins
    fn on_account_state(inner: &Rc<RefCell<Self>>) {
        // With synchronous dispatch the execution engine is still processing the fill or command,
        // so the sandbox checks once its own call or data completes
        if let Ok(mut inner) = inner.try_borrow_mut()
            && inner.event_handler.is_some()
        {
            inner.check_liquidation();
        }
    }

    // A spread fill follows the fills of its legs, which updated the account before it
    fn on_fill_applied(inner: &Rc<RefCell<Self>>, fill: &OrderFilled) {
        let is_spread = inner.try_borrow().is_ok_and(|inner| {
            inner
                .cache
                .borrow()
                .instrument(&fill.instrument_id)
                .is_some_and(InstrumentAny::is_spread)
        });

        if is_spread {
            Self::on_account_state(inner);
        }
    }

    // The execution engine declines a liquidation whose position another account changed first, and
    // the order would stay open
    fn on_fill_declined(inner: &Rc<RefCell<Self>>, fill: &OrderFilled) {
        let Ok(mut inner) = inner.try_borrow_mut() else {
            return;
        };

        if fill.account_id != inner.account_id
            || !inner
                .cache
                .borrow()
                .order(&fill.client_order_id)
                .is_some_and(|order| is_liquidation_order(&order))
        {
            return;
        }

        if let Some(engine) = inner.matching_engines.get_mut(&fill.instrument_id) {
            engine.discard_declined_fill(fill.trade_id);
        }

        let ts_now = inner.clock.borrow().timestamp_ns();
        inner.dispatch_order_event(OrderEventAny::Canceled(OrderCanceled::new(
            fill.trader_id,
            fill.strategy_id,
            fill.instrument_id,
            fill.client_order_id,
            UUID4::new(),
            ts_now,
            ts_now,
            false,
            Some(fill.venue_order_id),
            Some(fill.account_id),
            Some(Ustr::from(
                "Position changed before the liquidation applied",
            )),
        )));
    }

    fn on_instrument_status(inner: &Rc<RefCell<Self>>, status: &InstrumentStatus) {
        Self::drain_inbound(inner);
        inner.borrow_mut().process_instrument_status(status);
    }

    fn on_instrument_close(inner: &Rc<RefCell<Self>>, close: &InstrumentClose) {
        Self::drain_inbound(inner);
        let mut inner = inner.borrow_mut();
        inner.process_instrument_close(close);
        inner.check_synchronous_fills();
    }

    fn on_position_event(inner: &Rc<RefCell<Self>>, event: &PositionEvent) {
        let instrument_id = event.instrument_id();

        let Ok(mut inner) = inner.try_borrow_mut() else {
            log::debug!(
                "Skipping immediate expiration retry for {instrument_id} due to active sandbox borrow",
            );
            return;
        };

        if instrument_id.venue != inner.config.venue || event.account_id() != inner.account_id {
            return;
        }

        // Position events observe the cache after the fill has been applied
        let ts_now = inner.clock.borrow().timestamp_ns();
        if let Some(engine) = inner.matching_engines.get_mut(&instrument_id) {
            engine.process_instrument_expiration(ts_now);
        }

        inner.sync_expired_cleanup(instrument_id);
        inner.drain_oto_commands();
    }

    /// Applies every inbound command whose latency has elapsed, in `(due_ns, seq)` order, then
    /// arms the alert for the earliest command still queued.
    ///
    /// Called at the top of each data handler and public `process_*` method, so a command due
    /// before a tick is processed is applied before that tick, and by the alert when no data is
    /// flowing.
    fn drain_inbound(inner: &Rc<RefCell<Self>>) {
        // The alert fires on the runner task, where a nested msgbus dispatch may already hold the
        // borrow; the next data tick or public `process_*` call releases the queue instead.
        let Ok(mut this) = inner.try_borrow_mut() else {
            log::debug!("Skipping sandbox inbound drain due to active borrow");
            return;
        };

        if this.config.latency_model.is_none() {
            return;
        }

        let now_ns = this.clock.borrow().timestamp_ns();

        while let Some(delayed) = this.pop_due(now_ns) {
            if let Err(e) = this.apply_trading_command(&delayed.command) {
                log::error!("Error applying deferred command: {e}");
                this.refuse_command(
                    &delayed.command,
                    "Command could not be applied at the venue",
                );
            }
            this.check_synchronous_fills();
        }

        this.arm_inbound_alert(now_ns);
    }

    /// Takes every command still deferred by inbound latency, ordered for [`Self::refuse_discarded`]
    /// to unwind last-issued-first.
    fn take_inbound_queue(&mut self) -> Vec<DelayedCommand> {
        self.inflight_orders.clear();

        if self.inbound_queue.is_empty() {
            return Vec::new();
        }

        log::warn!(
            "Discarding {} command(s) still in flight at stop",
            self.inbound_queue.len(),
        );

        // Publish command outcomes before rejecting the submit they were queued behind
        let mut discarded = std::mem::take(&mut self.inbound_queue).into_vec();
        discarded.sort_unstable_by_key(|delayed| std::cmp::Reverse(delayed.seq));
        discarded
    }

    fn refuse_discarded(&self, discarded: Vec<DelayedCommand>) {
        let mut pending_denied = AHashSet::new();

        for delayed in discarded {
            self.refuse_command_deduped(
                &delayed.command,
                "Client stopped before the command was sent",
                &mut pending_denied,
            );
        }
    }

    /// Clears every command still deferred by inbound latency, without rejecting any of them:
    /// `reset` discards all client state, so there is nothing to release.
    fn clear_inbound_queue(&mut self) {
        self.inbound_queue.clear();
        self.inflight_orders.clear();
    }

    /// (Re)arms the `LiveClock` alert for the earliest queued `due_ns` while that is still ahead
    /// of `now_ns`.
    ///
    /// A due time already reached is not armed for: the drain releasing it is already pending on
    /// the runner, and an alert at a time the clock has passed only asks the clock to warn. The
    /// clock reads its own time again when arming, so a leg shorter than that gap can still warn.
    fn arm_inbound_alert(&self, now_ns: UnixNanos) {
        let Some(earliest_due) = self.inbound_queue.peek().map(|delayed| delayed.due_ns) else {
            return;
        };

        if earliest_due <= now_ns {
            return;
        }

        let name = inbound_alert_name(self.client_id);
        let armed_ns = self.clock.borrow().next_time_ns(&name);

        match armed_ns {
            // Already armed no later than the new earliest due, so that alert still wakes the drain
            Some(armed_ns) if armed_ns <= earliest_due => return,
            // Canceling first avoids the warning `replace_existing_timer` would log
            Some(_) => self.clock.borrow_mut().cancel_timer(&name),
            None => {}
        }

        let inner_weak = self.self_weak.clone();
        let alert_name = name.clone();

        let callback: Rc<dyn Fn(TimeEvent)> = Rc::new(move |_event: TimeEvent| {
            let Some(inner_rc) = inner_weak.upgrade() else {
                return;
            };

            // Retire the spent one-shot before the drain's exit path reads it back as still armed
            if let Ok(this) = inner_rc.try_borrow() {
                this.clock.borrow_mut().cancel_timer(&alert_name);
            }

            // The pass arms for whatever it leaves queued
            Self::drain_inbound(&inner_rc);
        });

        if let Err(e) = self.clock.borrow_mut().set_time_alert_ns(
            &name,
            earliest_due,
            Some(TimeEventCallback::from(callback)),
            Some(true),
        ) {
            log::error!("Failed to arm sandbox inbound alert '{name}': {e}");
        }
    }
}

/// A book at the last liquidation attempt, by the size at each price.
#[derive(Debug)]
struct LiquidationAttempt {
    update_count: u64,
    bids: AHashMap<Decimal, Decimal>,
    asks: AHashMap<Decimal, Decimal>,
}

impl LiquidationAttempt {
    fn new(book: &OrderBook) -> Self {
        Self {
            update_count: book.update_count,
            bids: book.bids_as_map(None).into_iter().collect(),
            asks: book.asks_as_map(None).into_iter().collect(),
        }
    }

    // Any level in the next update counts as new
    fn awaiting_update(update_count: u64) -> Self {
        Self {
            update_count,
            bids: AHashMap::new(),
            asks: AHashMap::new(),
        }
    }

    fn adds_liquidity(&self, previous: &Self, is_long: bool) -> bool {
        let (current, previous) = if is_long {
            (&self.bids, &previous.bids)
        } else {
            (&self.asks, &previous.asks)
        };
        current
            .iter()
            .any(|(price, size)| previous.get(price).is_none_or(|last| size > last))
    }
}

fn signed_fill_qty(fill: &OrderFilled) -> Decimal {
    let quantity = fill.last_qty.as_decimal();
    if fill.is_buy() { quantity } else { -quantity }
}

/// Adds an applied `fill`, which the cached position already includes, to its account's share.
fn add_to_shares(position_shares: &mut PositionShares, cache: &Cache, fill: &OrderFilled) {
    let Some(position_id) = fill.position_id else {
        return; // A spread order fills no position of its own
    };

    let shares = position_shares.entry(position_id).or_default();
    *shares.entry(fill.account_id).or_default() += signed_fill_qty(fill);

    let is_closed = if shares.len() == 1 {
        // A commission in the base currency can leave the sum short of zero
        !cache.is_position_open(&position_id)
    } else {
        shares.values().all(Decimal::is_zero)
    };

    if is_closed {
        position_shares.remove(&position_id);
    }
}

// Liquidation values positions from the last accepted update only
fn new_accepted_data() -> Cache {
    let config = CacheConfig {
        data_capacity: 1,
        bar_capacity: 1,
        ..Default::default()
    };
    Cache::new(Some(config), None)
}

fn inbound_alert_name(client_id: ClientId) -> String {
    format!("{client_id}-sandbox-inbound-alert")
}

fn check_quote_or_drop(context: &str, quote: &QuoteTick, instrument: &InstrumentAny) -> bool {
    if quote_matches_instrument_precision(quote, instrument) {
        return true;
    }

    log::warn!(
        "Dropping {context} for {} due to precision mismatch \
         (bid_px={}, ask_px={}, bid_sz={}, ask_sz={}, expected_price={}, expected_size={})",
        instrument.id(),
        quote.bid_price.precision,
        quote.ask_price.precision,
        quote.bid_size.precision,
        quote.ask_size.precision,
        instrument.price_precision(),
        instrument.size_precision(),
    );
    false
}

fn check_trade_or_drop(context: &str, trade: &TradeTick, instrument: &InstrumentAny) -> bool {
    if trade_matches_instrument_precision(trade, instrument) {
        return true;
    }

    log::warn!(
        "Dropping {context} for {} due to precision mismatch \
         (px={}, sz={}, expected_price={}, expected_size={})",
        instrument.id(),
        trade.price.precision,
        trade.size.precision,
        instrument.price_precision(),
        instrument.size_precision(),
    );
    false
}

fn check_bar_or_drop(context: &str, bar: &Bar, instrument: &InstrumentAny) -> bool {
    if bar_matches_instrument_precision(bar, instrument) {
        return true;
    }

    log::warn!(
        "Dropping {context} for {} due to precision mismatch \
         (open={}, high={}, low={}, close={}, volume={}, expected_price={}, expected_size={})",
        instrument.id(),
        bar.open.precision,
        bar.high.precision,
        bar.low.precision,
        bar.close.precision,
        bar.volume.precision,
        instrument.price_precision(),
        instrument.size_precision(),
    );
    false
}

fn has_last_price_orders(engine: &OrderMatchingEngine) -> bool {
    engine.get_core().iter_orders().any(|order| {
        matches!(
            order.trigger_type,
            Some(TriggerType::LastPrice | TriggerType::LastOrBidAsk)
        )
    })
}

fn last_price_key(account_id: AccountId, instrument_id: InstrumentId) -> String {
    let account_id = account_id.as_str();
    format!(
        "sandbox:last_price:{}:{account_id}:{instrument_id}",
        account_id.len()
    )
}

fn decode_last_price(data: &[u8]) -> Option<(Option<Price>, bool)> {
    let data = std::str::from_utf8(data).ok()?;
    let (value, last_stale) = data
        .strip_prefix(STALE_LAST_PRICE_PREFIX)
        .map_or((data, false), |price| (price, true));

    let last = if value == NO_LAST_PRICE {
        None
    } else {
        Some(value.parse().ok()?)
    };

    Some((last, last_stale))
}

fn quote_matches_instrument_precision(quote: &QuoteTick, instrument: &InstrumentAny) -> bool {
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    quote.bid_price.precision == price_precision
        && quote.ask_price.precision == price_precision
        && quote.bid_size.precision == size_precision
        && quote.ask_size.precision == size_precision
}

fn trade_matches_instrument_precision(trade: &TradeTick, instrument: &InstrumentAny) -> bool {
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    trade.price.precision == price_precision && trade.size.precision == size_precision
}

fn bar_matches_instrument_precision(bar: &Bar, instrument: &InstrumentAny) -> bool {
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    bar.open.precision == price_precision
        && bar.high.precision == price_precision
        && bar.low.precision == price_precision
        && bar.close.precision == price_precision
        && bar.volume.precision == size_precision
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_applied_fill_subscription_releases_handler_on_drop() {
        let unapplied_fills = Rc::new(RefCell::new(AHashSet::new()));
        let released = Rc::downgrade(&unapplied_fills);

        let subscription =
            AppliedFillSubscription::new(unapplied_fills, Rc::default(), Rc::default());
        drop(subscription);

        assert!(released.upgrade().is_none());
    }
}
