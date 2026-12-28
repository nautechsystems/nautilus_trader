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

use std::{cell::RefCell, collections::VecDeque, fmt::Debug, rc::Rc};

use ahash::{AHashMap, AHashSet};
use nautilus_common::{
    cache::Cache,
    clock::Clock,
    logging::{CMD, EVT, RECV, SEND},
    messages::{
        data::{
            DataCommand, SubscribeCommand, SubscribeQuotes, SubscribeTrades, UnsubscribeCommand,
            UnsubscribeQuotes, UnsubscribeTrades,
        },
        execution::{
            BatchModifyOrders, CancelAllOrders, CancelOrder, ModifyOrder, SubmitOrder,
            SubmitOrderList, TradingCommand,
        },
    },
    msgbus::{
        self, MessagingSwitchboard, TypedHandler, TypedIntoHandler,
        switchboard::{
            get_event_order_topic, get_order_canceled_topic, get_quotes_topic, get_trades_topic,
        },
    },
};
use nautilus_core::{UUID4, WeakCell};
use nautilus_model::{
    data::{OrderBookDeltas, QuoteTick, TradeTick},
    enums::{
        ContingencyType, OmsType, OrderSide, OrderStatus, OrderType, TimeInForce, TriggerType,
    },
    events::{
        OrderCancelDenied, OrderCanceled, OrderEmulated, OrderEventAny, OrderInitialized,
        OrderModifyDenied, OrderReleased, OrderUpdated,
    },
    identifiers::{ClientOrderId, ExecAlgorithmId, InstrumentId, PositionId, StrategyId},
    instruments::{Instrument, InstrumentAny, tick_scheme_rule_from_name},
    orders::{LimitOrder, MarketOrder, Order, OrderAny},
    types::{Price, Quantity},
};
use ustr::Ustr;

use super::{PendingMessage, handlers::OrderEmulatorOnEventHandler};
use crate::{
    matching::{MatchAction, OrderMatchingCore, RestingOrder},
    order_manager::{OrderManagerAction, manager::OrderManager},
    trailing::trailing_stop_calculate,
};

pub struct OrderEmulator {
    clock: Rc<RefCell<dyn Clock>>,
    cache: Rc<RefCell<Cache>>,
    manager: OrderManager,
    matching_cores: AHashMap<InstrumentId, OrderMatchingCore>,
    subscribed_strategies: AHashSet<StrategyId>,
    monitored_positions: AHashSet<PositionId>,
    quote_tick_handler: Option<TypedHandler<QuoteTick>>,
    trade_tick_handler: Option<TypedHandler<TradeTick>>,
    quote_handlers: AHashMap<InstrumentId, TypedHandler<QuoteTick>>,
    trade_handlers: AHashMap<InstrumentId, TypedHandler<TradeTick>>,
    on_event_handler: Option<TypedHandler<OrderEventAny>>,
    pending_messages: Rc<RefCell<VecDeque<PendingMessage>>>,
}

impl Debug for OrderEmulator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(OrderEmulator))
            .field("cores", &self.matching_cores.len())
            .field("subscribed_quotes", &self.quote_handlers.len())
            .field("subscribed_trades", &self.trade_handlers.len())
            .field("subscribed_strategies", &self.subscribed_strategies.len())
            .finish()
    }
}

impl OrderEmulator {
    pub fn new(clock: Rc<RefCell<dyn Clock>>, cache: Rc<RefCell<Cache>>) -> Self {
        let active_local = true;
        let manager = OrderManager::new(clock.clone(), cache.clone(), active_local);

        Self {
            clock,
            cache,
            manager,
            matching_cores: AHashMap::new(),
            subscribed_strategies: AHashSet::new(),
            monitored_positions: AHashSet::new(),
            quote_tick_handler: None,
            trade_tick_handler: None,
            quote_handlers: AHashMap::new(),
            trade_handlers: AHashMap::new(),
            on_event_handler: None,
            pending_messages: Rc::new(RefCell::new(VecDeque::new())),
        }
    }

    pub fn register_msgbus_handlers(emulator: &Rc<RefCell<Self>>) {
        let weak = WeakCell::from(Rc::downgrade(emulator));
        let pending_messages = emulator.borrow().pending_messages.clone();

        let execute_weak = weak.clone();
        let execute_pending = pending_messages.clone();
        let execute_handler = TypedIntoHandler::from(move |cmd: TradingCommand| {
            if let Some(emulator) = execute_weak.upgrade() {
                match emulator.try_borrow_mut() {
                    Ok(mut emulator) => emulator.execute(cmd),
                    Err(_) => execute_pending
                        .borrow_mut()
                        .push_back(PendingMessage::Command(Box::new(cmd))),
                }
            }
        });
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::order_emulator_execute(),
            execute_handler,
        );

        let quote_weak = weak.clone();
        let quote_handler = TypedHandler::from(move |quote: &QuoteTick| {
            if let Some(emulator) = quote_weak.upgrade() {
                emulator.borrow_mut().on_quote_tick(*quote);
            }
        });

        let trade_weak = weak.clone();
        let trade_handler = TypedHandler::from(move |trade: &TradeTick| {
            if let Some(emulator) = trade_weak.upgrade() {
                emulator.borrow_mut().on_trade_tick(*trade);
            }
        });

        let on_event_handler = TypedHandler::new(OrderEmulatorOnEventHandler::new(
            Ustr::from(UUID4::new().as_str()),
            weak,
            WeakCell::from(Rc::downgrade(&pending_messages)),
        ));

        let mut emulator = emulator.borrow_mut();
        emulator.quote_tick_handler = Some(quote_handler);
        emulator.trade_tick_handler = Some(trade_handler);
        emulator.on_event_handler = Some(on_event_handler);
    }

    pub fn set_on_event_handler(&mut self, handler: TypedHandler<OrderEventAny>) {
        self.on_event_handler = Some(handler);
    }

    /// Caches a submit order command for emulation tracking.
    pub fn cache_submit_order_command(&mut self, command: SubmitOrder) {
        self.manager.cache_submit_order_command(command);
    }

    /// Subscribes to quote data for the given instrument.
    fn subscribe_quotes_for_instrument(&mut self, instrument_id: InstrumentId) {
        if self.quote_handlers.contains_key(&instrument_id) {
            log::warn!("OrderEmulator attempted duplicate quote subscription for {instrument_id}");
            return;
        }

        let Some(handler) = self.quote_tick_handler.clone() else {
            log::warn!("Cannot subscribe to quotes: msgbus handlers not registered");
            return;
        };

        let topic = get_quotes_topic(instrument_id);
        self.quote_handlers.insert(instrument_id, handler.clone());
        msgbus::subscribe_quotes(topic.into(), handler, None);
        self.send_data_command(DataCommand::Subscribe(SubscribeCommand::Quotes(
            SubscribeQuotes::new(
                instrument_id,
                None,
                Some(instrument_id.venue),
                UUID4::new(),
                self.clock.borrow().timestamp_ns(),
                None,
                None,
            ),
        )));
    }

    /// Subscribes to trade data for the given instrument.
    fn subscribe_trades_for_instrument(&mut self, instrument_id: InstrumentId) {
        if self.trade_handlers.contains_key(&instrument_id) {
            log::warn!("OrderEmulator attempted duplicate trade subscription for {instrument_id}");
            return;
        }

        let Some(handler) = self.trade_tick_handler.clone() else {
            log::warn!("Cannot subscribe to trades: msgbus handlers not registered");
            return;
        };

        let topic = get_trades_topic(instrument_id);
        self.trade_handlers.insert(instrument_id, handler.clone());
        msgbus::subscribe_trades(topic.into(), handler, None);
        self.send_data_command(DataCommand::Subscribe(SubscribeCommand::Trades(
            SubscribeTrades::new(
                instrument_id,
                None,
                Some(instrument_id.venue),
                UUID4::new(),
                self.clock.borrow().timestamp_ns(),
                None,
                None,
            ),
        )));
    }

    #[must_use]
    pub fn subscribed_quotes(&self) -> Vec<InstrumentId> {
        let mut quotes: Vec<InstrumentId> = self.quote_handlers.keys().copied().collect();
        quotes.sort();
        quotes
    }

    #[must_use]
    pub fn subscribed_trades(&self) -> Vec<InstrumentId> {
        let mut trades: Vec<_> = self.trade_handlers.keys().copied().collect();
        trades.sort();
        trades
    }

    #[must_use]
    pub fn subscribed_strategy_count(&self) -> usize {
        self.subscribed_strategies.len()
    }

    #[must_use]
    pub fn monitored_position_count(&self) -> usize {
        self.monitored_positions.len()
    }

    #[must_use]
    pub fn get_submit_order_commands(&self) -> AHashMap<ClientOrderId, SubmitOrder> {
        self.manager.get_submit_order_commands()
    }

    #[must_use]
    pub fn get_matching_core(&self, instrument_id: &InstrumentId) -> Option<OrderMatchingCore> {
        self.matching_cores.get(instrument_id).cloned()
    }

    pub fn start(&mut self) {
        if let Err(e) = self.on_start() {
            log::error!("{e}");
        }

        log::info!("Started");
    }

    pub fn stop(&self) {
        self.on_stop();

        log::info!("Stopped");
    }

    pub fn reset(&mut self) {
        self.on_reset();

        log::info!("Reset");
    }

    pub fn dispose(&mut self) {
        self.on_dispose();

        log::info!("Disposed");
    }

    /// Recovers emulated orders from the cache on start.
    ///
    /// Handles recovery errors locally and returns `Ok(())`.
    #[allow(
        clippy::missing_errors_doc,
        reason = "startup handles recovery errors locally"
    )]
    pub fn on_start(&mut self) -> anyhow::Result<()> {
        let emulated_orders: Vec<ClientOrderId> = self
            .cache
            .borrow()
            .orders_emulated(None, None, None, None, None)
            .into_iter()
            .map(|order| order.client_order_id())
            .collect();

        if emulated_orders.is_empty() {
            log::debug!("No emulated orders to reactivate");
            return Ok(());
        }

        for client_order_id in emulated_orders {
            self.reactivate_order(client_order_id);
        }

        self.drain_pending_messages();

        Ok(())
    }

    fn reactivate_order(&mut self, client_order_id: ClientOrderId) {
        let Some(order) = self.cache.borrow().order_owned(&client_order_id) else {
            return;
        };

        if !matches!(
            order.status(),
            OrderStatus::Initialized | OrderStatus::Emulated
        ) {
            return; // No longer emulated
        }

        if let Some(parent_order_id) = order.parent_order_id() {
            let Some(parent_order) = self.cache.borrow().order_owned(&parent_order_id) else {
                log::warn!(
                    "Parent {parent_order_id} missing during reactivation of {client_order_id}"
                );
                self.cancel_managed_order(&order, None);
                return;
            };

            if self.should_cancel_reactivated_child(&parent_order) {
                self.cancel_managed_order(&order, None);
                return;
            }

            if parent_order.contingency_type() == Some(ContingencyType::Oto)
                && (parent_order.is_active_local() || parent_order.filled_qty().is_zero())
            {
                return; // Process contingency order later once parent triggered
            }
        }

        let (position_id, client_id) = {
            let cache = self.cache.borrow();

            (
                cache.position_id(&client_order_id).copied(),
                cache.client_id(&client_order_id).copied(),
            )
        };

        let command = SubmitOrder::new(
            order.trader_id(),
            client_id,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            order.exec_algorithm_id(),
            position_id,
            None, // params
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
            None, // correlation_id
            None, // causation_id
        );

        self.manager.cache_submit_order_command(command.clone());
        self.handle_submit_order(&command);
    }

    fn should_cancel_reactivated_child(&self, parent: &OrderAny) -> bool {
        if !parent.is_closed() {
            return false;
        }

        let cache = self.cache.borrow();

        let Some(id) = parent.position_id() else {
            return self.manager.snapshot_position_id(parent).is_none();
        };

        if let Some(position) = cache.position_ref(&id) {
            // A reopened NETTING position can reuse the ID without the parent's fills
            return position.is_closed()
                || (cache.oms_type(&id) == Some(OmsType::Netting)
                    && parent.filled_qty().is_positive()
                    && !OrderManager::parent_matches_position(&position, parent));
        }

        // Spread fills carry a position ID without creating a position
        !cache
            .instrument(&parent.instrument_id())
            .is_some_and(InstrumentAny::is_spread)
    }

    pub fn on_event(&mut self, event: &OrderEventAny) {
        log::info!("{RECV}{EVT} {event}");

        let actions = self.manager.handle_event(event);
        self.dispatch_manager_actions(actions, Some(event.event_id()));

        if let Some(order) = self.cache.borrow().order(&event.client_order_id())
            && order.is_closed()
            && let Some(matching_core) = self.matching_cores.get_mut(&order.instrument_id())
            && let Err(e) = matching_core.delete_order(event.client_order_id())
        {
            log::debug!("Error deleting order: {e}");
        }
        // else: Order not in cache yet

        self.drain_pending_messages();
    }

    fn drain_pending_messages(&mut self) {
        loop {
            let message = self.pending_messages.borrow_mut().pop_front();
            match message {
                Some(PendingMessage::Command(command)) => self.execute(*command),
                Some(PendingMessage::Event(event)) => self.on_event(&event),
                None => break,
            }
        }
    }

    pub const fn on_stop(&self) {}

    pub fn on_reset(&mut self) {
        self.manager.reset();
        self.pending_messages.borrow_mut().clear();
        self.matching_cores.clear();
        self.unsubscribe_all_market_data();
        self.unsubscribe_strategy_order_events();
        self.monitored_positions.clear();
    }

    pub fn on_dispose(&mut self) {
        self.on_reset();
    }

    fn unsubscribe_all_market_data(&mut self) {
        // Sort so the emitted unsubscribe commands, and the UUID4 draws they consume,
        // follow the same sequence across runs; the handler maps are AHash-backed.
        for instrument_id in self.subscribed_quotes() {
            self.unsubscribe_quotes_for_instrument(instrument_id);
        }

        for instrument_id in self.subscribed_trades() {
            self.unsubscribe_trades_for_instrument(instrument_id);
        }
    }

    fn unsubscribe_quotes_for_instrument(&mut self, instrument_id: InstrumentId) {
        if let Some(handler) = self.quote_handlers.remove(&instrument_id) {
            let topic = get_quotes_topic(instrument_id);
            msgbus::unsubscribe_quotes(topic.into(), &handler);
        }

        self.send_data_command(DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(
            UnsubscribeQuotes::new(
                instrument_id,
                None,
                Some(instrument_id.venue),
                UUID4::new(),
                self.clock.borrow().timestamp_ns(),
                None,
                None,
            ),
        )));
    }

    fn unsubscribe_trades_for_instrument(&mut self, instrument_id: InstrumentId) {
        if let Some(handler) = self.trade_handlers.remove(&instrument_id) {
            let topic = get_trades_topic(instrument_id);
            msgbus::unsubscribe_trades(topic.into(), &handler);
        }

        self.send_data_command(DataCommand::Unsubscribe(UnsubscribeCommand::Trades(
            UnsubscribeTrades::new(
                instrument_id,
                None,
                Some(instrument_id.venue),
                UUID4::new(),
                self.clock.borrow().timestamp_ns(),
                None,
                None,
            ),
        )));
    }

    fn unsubscribe_strategy_order_events(&mut self) {
        let mut strategy_ids: Vec<_> = self.subscribed_strategies.drain().collect();
        strategy_ids.sort();
        let Some(handler) = &self.on_event_handler else {
            return;
        };

        for strategy_id in strategy_ids {
            msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), handler);
        }
    }

    pub fn execute(&mut self, command: TradingCommand) {
        log::info!("{RECV}{CMD} {command}");

        match command {
            TradingCommand::SubmitOrder(command) => self.handle_submit_order(&command),
            TradingCommand::SubmitOrderList(ref command) => self.handle_submit_order_list(command),
            TradingCommand::ModifyOrder(ref command) => self.handle_modify_order(command),
            TradingCommand::ModifyOrders(ref command) => self.handle_batch_modify_orders(command),
            TradingCommand::CancelOrder(command) => self.handle_cancel_order(command),
            TradingCommand::CancelAllOrders(ref command) => self.handle_cancel_all_orders(command),
            _ => log::error!("Cannot handle command: unrecognized {command}"),
        }

        self.drain_pending_messages();
    }

    fn dispatch_manager_actions(
        &mut self,
        actions: Vec<OrderManagerAction>,
        causation_id: Option<UUID4>,
    ) {
        for action in actions {
            self.dispatch_manager_action_with_causation(action, causation_id);
        }
    }

    #[cfg(test)]
    fn dispatch_manager_action(&mut self, action: OrderManagerAction) {
        self.dispatch_manager_action_with_causation(action, None);
    }

    fn dispatch_manager_action_with_causation(
        &mut self,
        action: OrderManagerAction,
        causation_id: Option<UUID4>,
    ) {
        match action {
            OrderManagerAction::PublishInitialized(event) => publish_order_event(&event),
            OrderManagerAction::SubmitToEmulator(command) => self.handle_submit_order(&command),
            OrderManagerAction::SubmitToRisk(command) => {
                self.send_risk_command(TradingCommand::SubmitOrder(command));
            }
            OrderManagerAction::SubmitToAlgorithm {
                command,
                exec_algorithm_id,
            } => self.send_algo_command(command, exec_algorithm_id),
            OrderManagerAction::CancelLocal(order) => {
                self.cancel_order_with_causation(&order, causation_id);
            }
            OrderManagerAction::ModifyLocalQuantity {
                mut order,
                quantity,
            } => {
                self.update_order_with_causation(&mut order, quantity, causation_id);
            }
        }
    }

    fn cancel_managed_order(&mut self, order: &OrderAny, causation_id: Option<UUID4>) {
        let actions = self.manager.cancel_order(order);
        self.dispatch_manager_actions(actions, causation_id);
    }

    /// # Panics
    ///
    /// Panics if the emulation trigger type is not set or if the order is not in the cache.
    pub fn handle_submit_order(&mut self, command: &SubmitOrder) {
        let client_order_id = command.client_order_id;

        let mut order = self
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .expect("order must exist in cache");

        if order.is_closed() {
            return;
        }

        if !self
            .manager
            .get_submit_order_commands()
            .contains_key(&client_order_id)
        {
            self.manager.cache_submit_order_command(command.clone());
        }

        let emulation_trigger = order
            .emulation_trigger()
            .expect("order.emulation_trigger must be set");

        if !matches!(
            emulation_trigger,
            TriggerType::Default | TriggerType::BidAsk | TriggerType::LastPrice
        ) {
            log::error!("Cannot emulate order: `TriggerType` {emulation_trigger:?} not supported");
            self.cancel_managed_order(&order, Some(command.command_id));
            return;
        }

        let trigger_instrument_id = trigger_instrument_id(&order);

        let Some(mut matching_core) =
            self.get_or_create_matching_core(trigger_instrument_id, emulation_trigger)
        else {
            self.cancel_managed_order(&order, Some(command.command_id));
            return;
        };

        if is_trailing_stop(order.order_type())
            && !self.prepare_trailing_stop_submit(&mut order, Some(command.command_id))
        {
            return;
        }

        self.check_monitoring(command.strategy_id, command.position_id);

        let match_info = matching_core_entry(&order);
        if let Some(action) = match_emulated_order(&matching_core, &match_info) {
            self.dispatch_match_action(action);
        }

        self.subscribe_market_data(trigger_instrument_id, emulation_trigger);

        if !self
            .manager
            .get_submit_order_commands()
            .contains_key(&client_order_id)
        {
            return; // Already released
        }

        matching_core.add_order(match_info);

        if order.status() == OrderStatus::Initialized
            && !self.emulate_order(&mut order, Some(command.command_id))
        {
            return;
        }

        // Since we are cloning the matching core, we need to insert it back into the original hashmap
        self.matching_cores
            .insert(trigger_instrument_id, matching_core);

        log::info!("Emulating {order}");
    }

    fn prepare_trailing_stop_submit(
        &mut self,
        order: &mut OrderAny,
        causation_id: Option<UUID4>,
    ) -> bool {
        self.update_trailing_stop_order(order);

        if order.trigger_price().is_none()
            && is_order_activated(order)
            && order.status() != OrderStatus::Emulated
        {
            log::error!(
                "Cannot handle trailing stop order with no trigger_price and no market updates"
            );
            self.cancel_managed_order(order, causation_id);
            return false;
        }

        true
    }

    fn subscribe_market_data(
        &mut self,
        instrument_id: InstrumentId,
        emulation_trigger: TriggerType,
    ) {
        match emulation_trigger {
            TriggerType::Default | TriggerType::BidAsk
                if !self.quote_handlers.contains_key(&instrument_id) =>
            {
                self.subscribe_quotes_for_instrument(instrument_id);
            }
            TriggerType::LastPrice if !self.trade_handlers.contains_key(&instrument_id) => {
                self.subscribe_trades_for_instrument(instrument_id);
            }
            _ => {}
        }
    }

    fn emulate_order(&self, order: &mut OrderAny, causation_id: Option<UUID4>) -> bool {
        let event = OrderEmulated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
            self.clock.borrow().timestamp_ns(),
            causation_id,
        );

        let event = OrderEventAny::Emulated(event);
        *order = match self.cache.borrow_mut().update_order(&event) {
            Ok(order) => order,
            Err(e) => {
                log::error!("Cannot apply order event: {e:?}");
                return false;
            }
        };

        self.send_risk_event(event.clone());

        let topic = get_event_order_topic(order.strategy_id());
        msgbus::publish_order_event(topic, &event);
        true
    }

    fn get_or_create_matching_core(
        &mut self,
        instrument_id: InstrumentId,
        emulation_trigger: TriggerType,
    ) -> Option<OrderMatchingCore> {
        if let Some(matching_core) = self.matching_cores.get_mut(&instrument_id) {
            seed_matching_core(matching_core, &self.cache.borrow(), emulation_trigger);
            return Some(matching_core.clone());
        }

        let (instrument_id, price_increment) = {
            let cache = self.cache.borrow();
            if instrument_id.is_synthetic() {
                match cache.try_synthetic(&instrument_id) {
                    Ok(synthetic) => (synthetic.id, synthetic.price_increment),
                    Err(e) => {
                        log::error!("Cannot emulate order: {e}");
                        return None;
                    }
                }
            } else if let Some(instrument) = cache.instrument(&instrument_id) {
                (instrument.id(), instrument.price_increment())
            } else {
                log::error!("Cannot emulate order: no instrument {instrument_id} for trigger");
                return None;
            }
        };

        let mut matching_core = OrderMatchingCore::new(instrument_id, price_increment);
        seed_matching_core(&mut matching_core, &self.cache.borrow(), emulation_trigger);

        self.matching_cores
            .insert(instrument_id, matching_core.clone());

        log::info!("Creating matching core for {instrument_id:?}");
        Some(matching_core)
    }

    fn handle_submit_order_list(&mut self, command: &SubmitOrderList) {
        self.check_monitoring(command.strategy_id, command.position_id);

        let orders: Vec<OrderAny> = self
            .cache
            .borrow()
            .orders_for_ids(&command.order_list.client_order_ids, &command);

        for order in &orders {
            let Some(order) = self.cache.borrow().order_owned(&order.client_order_id()) else {
                continue;
            };

            if order.is_closed() {
                continue;
            }

            if let Some(parent_order_id) = order.parent_order_id() {
                let cache = self.cache.borrow();

                let Some(parent_order) = cache.order(&parent_order_id) else {
                    log::error!("Parent order for {} not found", order.client_order_id());
                    continue;
                };

                if parent_order.contingency_type() == Some(ContingencyType::Oto) {
                    continue; // Process contingency order later once parent triggered
                }
            }

            match self.manager.create_new_submit_order(
                &order,
                command.position_id,
                command.client_id,
                command.correlation_id,
                Some(command.command_id),
            ) {
                Ok(actions) => self.dispatch_manager_actions(actions, Some(command.command_id)),
                Err(e) => log::error!("Error creating new submit order: {e}"),
            }
        }
    }

    fn handle_modify_order(&mut self, command: &ModifyOrder) {
        let Some(order) = self.cache.borrow().order_owned(&command.client_order_id) else {
            self.deny_modify_command(command, "Order not found in cache");
            return;
        };

        if order.is_closed() {
            self.deny_modify_command(command, "Order already closed");
            return;
        }

        let price = command.price.or_else(|| order.price());
        let trigger_price = command.trigger_price.or_else(|| order.trigger_price());
        let ts_now = self.clock.borrow().timestamp_ns();

        let event = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            command.quantity.unwrap_or(order.quantity()),
            UUID4::new(),
            ts_now,
            ts_now,
            false,
            order.venue_order_id(),
            order.account_id(),
            price,
            trigger_price,
            None,
            order.is_quote_quantity(),
            Some(command.command_id),
        );

        let event = OrderEventAny::Updated(event);

        // Apply locally as for cancels, sending to the execution engine would re-enter it
        // when a strategy modifies from an order or position event handler.
        self.apply_order_event(&event);

        // A synchronous event handler may supersede this update before dispatch returns
        let Some(order) = self
            .cache
            .borrow()
            .order(&command.client_order_id)
            .filter(|order| order.last_event() == &event)
            .map(|order| order.clone())
        else {
            return;
        };

        if !self
            .manager
            .get_submit_order_commands()
            .contains_key(&command.client_order_id)
        {
            return;
        }

        let trigger_instrument_id = trigger_instrument_id(&order);

        let Some(matching_core) = self.matching_cores.get_mut(&trigger_instrument_id) else {
            log::error!(
                "Cannot handle `ModifyOrder`: no matching core for trigger instrument {trigger_instrument_id}"
            );
            return;
        };

        if let Err(e) = matching_core.delete_order(order.client_order_id()) {
            log::debug!("Cannot update order match info: {e:?}");
        }

        let match_info = matching_core_entry(&order);
        if let Some(action) = match_emulated_order(matching_core, &match_info) {
            self.dispatch_match_action(action);
        }

        // Hold in matching core unless the match released the order
        if self
            .manager
            .get_submit_order_commands()
            .contains_key(&command.client_order_id)
            && let Some(matching_core) = self.matching_cores.get_mut(&trigger_instrument_id)
        {
            matching_core.add_order(match_info);
        }
    }

    fn handle_batch_modify_orders(&mut self, command: &BatchModifyOrders) {
        for modify in &command.modifies {
            self.handle_modify_order(modify);
        }
    }

    pub fn handle_cancel_order(&mut self, command: CancelOrder) {
        let Some(order) = self.cache.borrow().order_owned(&command.client_order_id) else {
            self.deny_cancel_command(&command, "Order not found in cache");
            return;
        };

        if order.is_closed() {
            self.deny_cancel_command(&command, "Order already closed");
            return;
        }

        let trigger_instrument_id = trigger_instrument_id(&order);

        let Some(matching_core) = self.matching_cores.get(&trigger_instrument_id) else {
            self.cancel_managed_order(&order, Some(command.command_id));
            return;
        };

        if !matching_core.order_exists(order.client_order_id())
            && order.is_open()
            && !order.is_pending_cancel()
        {
            // Order not held in the emulator
            self.send_exec_command(TradingCommand::CancelOrder(command));
        } else {
            self.cancel_managed_order(&order, Some(command.command_id));
        }
    }

    fn handle_cancel_all_orders(&mut self, command: &CancelAllOrders) {
        let mut ids_to_cancel: Vec<ClientOrderId> = self
            .matching_cores
            .values()
            .flat_map(OrderMatchingCore::iter_orders)
            .map(|order| order.client_order_id)
            .collect();
        ids_to_cancel.sort_unstable();
        ids_to_cancel.dedup();

        {
            let cache = self.cache.borrow();
            ids_to_cancel.retain(|client_order_id| {
                let Some(order) = cache.order(client_order_id) else {
                    return false;
                };

                order.instrument_id() == command.instrument_id
                    && command
                        .order_side
                        .is_none_or(|side| order.order_side() == side)
                    && command.client_id.is_none_or(|client_id| {
                        cache
                            .client_id(client_order_id)
                            .is_some_and(|order_client_id| *order_client_id == client_id)
                    })
            });
        }

        let cancel_all_id = command.causation_id.unwrap_or(command.command_id);

        for id in ids_to_cancel {
            let Some(order) = self.cache.borrow().order_owned(&id) else {
                continue;
            };

            self.cancel_managed_order(&order, Some(cancel_all_id));
        }
    }

    pub fn update_order(&mut self, order: &mut OrderAny, new_quantity: Quantity) {
        self.update_order_with_causation(order, new_quantity, None);
    }

    fn update_order_with_causation(
        &self,
        order: &mut OrderAny,
        new_quantity: Quantity,
        causation_id: Option<UUID4>,
    ) {
        log::info!(
            "Updating order {} quantity to {new_quantity}",
            order.client_order_id(),
        );

        let ts_now = self.clock.borrow().timestamp_ns();
        let event = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            new_quantity,
            UUID4::new(),
            ts_now,
            ts_now,
            false,
            None,
            order.account_id(),
            None,
            None,
            None,
            order.is_quote_quantity(),
            causation_id,
        );

        let event = OrderEventAny::Updated(event);

        *order = match self.cache.borrow_mut().update_order(&event) {
            Ok(order) => order,
            Err(e) => {
                log::error!("Cannot apply order event: {e:?}");
                return;
            }
        };

        self.send_risk_event(event);
    }

    pub fn on_order_book_deltas(&mut self, deltas: &OrderBookDeltas) {
        log::debug!("Processing {deltas:?}");

        let instrument_id = &deltas.instrument_id;

        let Some(matching_core) = self.matching_cores.get_mut(instrument_id) else {
            log::error!(
                "Cannot handle `OrderBookDeltas`: no matching core for instrument {}",
                deltas.instrument_id
            );
            return;
        };

        if let Some(book) = self.cache.borrow().order_book(instrument_id) {
            if let Some(best_bid) = book.best_bid_price() {
                matching_core.set_bid_raw(best_bid);
            }

            if let Some(best_ask) = book.best_ask_price() {
                matching_core.set_ask_raw(best_ask);
            }
        } else {
            log::error!(
                "Cannot handle `OrderBookDeltas`: no book being maintained for {}",
                deltas.instrument_id
            );
        }

        self.iterate_orders(instrument_id);
    }

    pub fn on_quote_tick(&mut self, quote: QuoteTick) {
        log::debug!("Processing {quote}:?");

        let instrument_id = &quote.instrument_id;
        if let Some(matching_core) = self.matching_cores.get_mut(instrument_id) {
            matching_core.set_bid_raw(quote.bid_price);
            matching_core.set_ask_raw(quote.ask_price);

            self.iterate_orders(instrument_id);
        } else {
            log::error!(
                "Cannot handle `QuoteTick`: no matching core for instrument {}",
                quote.instrument_id
            );
        }
    }

    pub fn on_trade_tick(&mut self, trade: TradeTick) {
        log::debug!("Processing {trade:?}");

        let instrument_id = &trade.instrument_id;
        if let Some(matching_core) = self.matching_cores.get_mut(instrument_id) {
            matching_core.set_last_raw(trade.price);
            self.iterate_orders(instrument_id);
        } else {
            log::error!(
                "Cannot handle `TradeTick`: no matching core for instrument {}",
                trade.instrument_id
            );
        }
    }

    fn iterate_orders(&mut self, instrument_id: &InstrumentId) {
        // Process bid actions before ask actions so cross-side
        // contingencies (OCO/OUO) mutate state between sides
        if !self.dispatch_side_matches(instrument_id, OrderSide::Buy) {
            log::error!("Cannot iterate orders: no matching core for instrument {instrument_id}");
            return;
        }

        if !self.dispatch_side_matches(instrument_id, OrderSide::Sell) {
            return;
        }

        // Re-snapshot orders after actions to avoid stale trailing stop updates
        let Some(orders) = self
            .matching_cores
            .get(instrument_id)
            .map(OrderMatchingCore::get_orders)
        else {
            return;
        };

        for match_info in orders {
            if !is_trailing_stop(match_info.order_type) {
                continue;
            }

            let Some(mut order) = self.cache.borrow().order_owned(&match_info.client_order_id)
            else {
                continue;
            };

            if order.is_closed() {
                continue;
            }

            self.update_trailing_stop_order(&mut order);
        }

        self.drain_pending_messages();
    }

    fn dispatch_side_matches(&mut self, instrument_id: &InstrumentId, side: OrderSide) -> bool {
        let Some(matching_core) = self.matching_cores.get(instrument_id) else {
            return false;
        };

        let actions: Vec<_> = match side {
            OrderSide::Buy => matching_core
                .iter_bid_orders()
                .filter_map(|order| match_emulated_order(matching_core, order))
                .collect(),
            OrderSide::Sell => matching_core
                .iter_ask_orders()
                .filter_map(|order| match_emulated_order(matching_core, order))
                .collect(),
        };

        for action in actions {
            self.dispatch_held_match(action, instrument_id);
        }

        true
    }

    fn dispatch_held_match(&mut self, action: MatchAction, instrument_id: &InstrumentId) {
        let client_order_id = match action {
            MatchAction::FillLimit(id) | MatchAction::TriggerStop(id) => id,
        };

        let Some(core) = self.matching_cores.get(instrument_id) else {
            return;
        };

        let Some(order) = core.get_order(client_order_id) else {
            return;
        };

        let Some(action) = match_emulated_order(core, order) else {
            return;
        };

        self.dispatch_match_action(action);
    }

    fn dispatch_match_action(&mut self, action: MatchAction) {
        match action {
            MatchAction::FillLimit(id) => self.fill_limit_order(id),
            MatchAction::TriggerStop(id) => self.trigger_stop_order(id),
        }

        self.drain_pending_messages();
    }

    pub fn cancel_order(&mut self, order: &OrderAny) {
        self.cancel_order_with_causation(order, None);
    }

    fn cancel_order_with_causation(&mut self, order: &OrderAny, causation_id: Option<UUID4>) {
        log::info!("Canceling order {}", order.client_order_id());

        let trigger_instrument_id = trigger_instrument_id(order);
        if let Some(matching_core) = self.matching_cores.get_mut(&trigger_instrument_id)
            && let Err(e) = matching_core.delete_order(order.client_order_id())
        {
            log::debug!("Cannot delete order: {e:?}");
        }

        self.manager
            .pop_submit_order_command(order.client_order_id());

        self.cache
            .borrow_mut()
            .update_order_pending_cancel_local(order);

        let ts_now = self.clock.borrow().timestamp_ns();
        let event = OrderCanceled::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            UUID4::new(),
            ts_now,
            ts_now,
            false,
            order.venue_order_id(),
            order.account_id(),
            None,
            causation_id,
        );

        self.apply_order_event(&OrderEventAny::Canceled(event));
    }

    fn check_monitoring(&mut self, strategy_id: StrategyId, position_id: Option<PositionId>) {
        if !self.subscribed_strategies.contains(&strategy_id) {
            // Subscribe to strategy order events
            if let Some(handler) = &self.on_event_handler {
                msgbus::subscribe_order_events(
                    format!("events.order.{strategy_id}").into(),
                    handler.clone(),
                    None,
                );
                self.subscribed_strategies.insert(strategy_id);
                log::info!("Subscribed to strategy {strategy_id} order events");
            }
        }

        if let Some(position_id) = position_id {
            self.monitored_positions.insert(position_id);
        }
    }

    /// # Panics
    ///
    /// Panics if the order type is invalid for a stop order.
    pub fn trigger_stop_order(&mut self, client_order_id: ClientOrderId) {
        let order = match self.cache.borrow().order_owned(&client_order_id) {
            Some(order) => order,
            None => {
                log::error!(
                    "Cannot trigger stop order: order {client_order_id} not found in cache"
                );
                return;
            }
        };

        match order.order_type() {
            OrderType::StopLimit | OrderType::LimitIfTouched | OrderType::TrailingStopLimit => {
                self.fill_limit_order(client_order_id);
            }
            OrderType::Market
            | OrderType::MarketIfTouched
            | OrderType::StopMarket
            | OrderType::TrailingStopMarket => self.fill_market_order(client_order_id),
            _ => panic!("invalid `OrderType`, was {}", order.order_type()),
        }
    }

    /// Releases an emulated limit-type order as a limit order,
    /// or a plain limit order as a market order.
    ///
    /// Retains the command when market data is unavailable or the limit order cannot be built.
    /// Returns without releasing a limit-type order when its command is missing.
    ///
    /// # Panics
    ///
    /// Panics if a plain limit order is ready for market release but its command is missing.
    pub fn fill_limit_order(&mut self, client_order_id: ClientOrderId) {
        self.release_order(client_order_id, ReleaseType::Limit);
    }

    /// Releases an emulated order as a market order, converting GTD to GTC.
    ///
    /// Retains the command when market data is unavailable.
    ///
    /// # Panics
    ///
    /// Panics if an order is ready for market release but its command is missing.
    pub fn fill_market_order(&mut self, client_order_id: ClientOrderId) {
        self.release_order(client_order_id, ReleaseType::Market);
    }

    fn release_order(&mut self, client_order_id: ClientOrderId, release_type: ReleaseType) {
        let kind = release_type.as_str();

        let Some(order) = self.cache.borrow().order_owned(&client_order_id) else {
            log::error!("Cannot fill {kind} order: order {client_order_id} not found in cache");
            return;
        };

        if matches!(
            (release_type, order.order_type()),
            (ReleaseType::Limit, OrderType::Limit)
        ) {
            self.fill_market_order(client_order_id);
            return;
        }

        let trigger_instrument_id = trigger_instrument_id(&order);

        let Some(matching_core) = self.matching_cores.get(&trigger_instrument_id) else {
            log::error!(
                "Cannot fill {kind} order: no matching core for instrument {trigger_instrument_id}"
            );
            return;
        };

        let Some(released_price) =
            self.validate_release(&order, matching_core, trigger_instrument_id)
        else {
            return;
        };

        // Build before taking the command, so a failed transform leaves the order emulated
        let limit_order = match release_type {
            ReleaseType::Limit => {
                let Some(transformed) = self.transform_limit_order(&order, trigger_instrument_id)
                else {
                    return;
                };

                Some(transformed)
            }
            ReleaseType::Market => None,
        };

        let command = self.manager.pop_submit_order_command(client_order_id);

        let command = match release_type {
            ReleaseType::Limit => {
                let Some(command) = command else {
                    return;
                };

                command
            }
            ReleaseType::Market => {
                command.expect("invalid operation `fill_market_order` with no command")
            }
        };

        let Some(matching_core) = self.matching_cores.get_mut(&trigger_instrument_id) else {
            return;
        };

        if let Err(e) = matching_core.delete_order(client_order_id) {
            match release_type {
                ReleaseType::Limit => log::debug!("Error deleting order: {e:?}"),
                ReleaseType::Market => log::debug!("Cannot delete order: {e:?}"),
            }
        }

        let transformed = self.finalize_released_order(&order, limit_order);

        self.submit_released_order(&transformed, command, released_price, release_type);
    }

    fn finalize_released_order(
        &self,
        order: &OrderAny,
        limit_order: Option<LimitOrder>,
    ) -> OrderAny {
        match limit_order {
            Some(mut transformed) => {
                transformed.liquidity_side = order.liquidity_side();
                transformed.prepend_events(order.events().into_iter().cloned());
                OrderAny::Limit(transformed)
            }
            None => {
                let mut transformed = self.transform_market_order(order);
                transformed.prepend_events(order.events().into_iter().cloned());
                OrderAny::Market(transformed)
            }
        }
    }

    fn validate_release(
        &self,
        order: &OrderAny,
        matching_core: &OrderMatchingCore,
        trigger_instrument_id: InstrumentId,
    ) -> Option<Price> {
        let released_price = if order.emulation_trigger() == Some(TriggerType::LastPrice) {
            matching_core.last
        } else {
            match order.order_side() {
                OrderSide::Buy => matching_core.ask,
                OrderSide::Sell => matching_core.bid,
            }
        };

        if released_price.is_none() {
            log::warn!(
                "Cannot release order {} yet: no market data available for {trigger_instrument_id}, will retry on next update",
                order.client_order_id(),
            );
            return None;
        }

        released_price
    }

    fn transform_limit_order(
        &self,
        order: &OrderAny,
        trigger_instrument_id: InstrumentId,
    ) -> Option<LimitOrder> {
        let client_order_id = order.client_order_id();

        // A trailing stop limit has no limit price until its trailing calculation succeeds
        let Some(price) = order.price() else {
            log::warn!(
                "Cannot release order {client_order_id} yet: no limit price, will retry on next update"
            );
            return None;
        };

        // Quantity updates leave `display_qty` unchanged, so it can exceed the order quantity
        let display_qty = order
            .display_qty()
            .map(|display_qty| display_qty.min(order.quantity()));

        let transformed = match LimitOrder::new_checked(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.order_side(),
            order.quantity(),
            price,
            order.time_in_force(),
            order.expire_time(),
            order.is_post_only(),
            order.is_reduce_only(),
            order.is_quote_quantity(),
            display_qty,
            None,
            Some(trigger_instrument_id),
            order.contingency_type(),
            order.order_list_id(),
            order.linked_order_ids().map(Vec::from),
            order.parent_order_id(),
            order.exec_algorithm_id(),
            order.exec_algorithm_params().cloned(),
            order.exec_spawn_id(),
            order.tags().map(Vec::from),
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
        ) {
            Ok(transformed) => transformed,
            Err(e) => {
                log::error!("Cannot release order {client_order_id} as a limit order: {e}");
                return None;
            }
        };

        Some(transformed)
    }

    fn transform_market_order(&self, order: &OrderAny) -> MarketOrder {
        // Market orders reject GTD, so a released GTD order becomes GTC
        let time_in_force = match order.time_in_force() {
            TimeInForce::Gtd => TimeInForce::Gtc,
            time_in_force => time_in_force,
        };

        MarketOrder::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.order_side(),
            order.quantity(),
            time_in_force,
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
            order.is_reduce_only(),
            order.is_quote_quantity(),
            order.contingency_type(),
            order.order_list_id(),
            order.linked_order_ids().map(Vec::from),
            order.parent_order_id(),
            order.exec_algorithm_id(),
            order.exec_algorithm_params().cloned(),
            order.exec_spawn_id(),
            order.tags().map(Vec::from),
        )
    }

    fn submit_released_order(
        &self,
        transformed: &OrderAny,
        mut command: SubmitOrder,
        released_price: Price,
        release_type: ReleaseType,
    ) {
        let client_order_id = transformed.client_order_id();
        command.order_init = OrderInitialized::from(transformed);
        let add_result = self.cache.borrow_mut().add_order(
            transformed.clone(),
            command.position_id,
            command.client_id,
            true,
        );

        if let Err(e) = add_result {
            log::error!("Failed to add order: {e}");
        } else {
            let topic = get_event_order_topic(transformed.strategy_id());
            msgbus::publish_order_event(topic, transformed.last_event());
        }

        // Preserve the release branches' distinct clock-read and event-ID ordering
        let (event_id, ts_event, ts_init) = match release_type {
            ReleaseType::Limit => (
                UUID4::new(),
                self.clock.borrow().timestamp_ns(),
                self.clock.borrow().timestamp_ns(),
            ),
            ReleaseType::Market => {
                let ts_now = self.clock.borrow().timestamp_ns();
                (UUID4::new(), ts_now, ts_now)
            }
        };

        let event = OrderReleased::new(
            transformed.trader_id(),
            transformed.strategy_id(),
            transformed.instrument_id(),
            client_order_id,
            released_price,
            event_id,
            ts_event,
            ts_init,
            Some(command.command_id),
        );

        let event = OrderEventAny::Released(event);
        let updated = match self.cache.borrow_mut().update_order(&event) {
            Ok(order) => order,
            Err(e) => {
                log::error!("Failed to apply order event: {e}");
                return;
            }
        };

        self.send_risk_event(event.clone());

        log::info!("Releasing order {client_order_id}");

        let topic = get_event_order_topic(updated.strategy_id());
        msgbus::publish_order_event(topic, &event);

        if let Some(exec_algorithm_id) = transformed.exec_algorithm_id() {
            self.send_algo_command(command, exec_algorithm_id);
        } else {
            self.send_risk_command(TradingCommand::SubmitOrder(command));
        }
    }

    fn update_trailing_stop_order(&mut self, order: &mut OrderAny) {
        let trigger_instrument_id = trigger_instrument_id(order);

        let Some(matching_core) = self.matching_cores.get(&trigger_instrument_id) else {
            log::error!(
                "Cannot update trailing-stop order: no matching core for instrument {trigger_instrument_id}"
            );
            return;
        };

        let price_increment = matching_core.price_increment;
        let (bid, ask, last) =
            self.resolve_trailing_stop_prices(matching_core, order.emulation_trigger());
        let was_activated = is_order_activated(order);

        if !self.maybe_activate_trailing_stop(order, bid, ask, last) {
            return; // Not yet activated
        }

        if !was_activated {
            // Activation transitioned: re-key the held entry from its inert
            // pre-activation state regardless of the trailing outcome below.
            self.refresh_matching_core_entry(order, trigger_instrument_id);
        }

        let tick_scheme = self
            .cache
            .borrow()
            .instrument(&trigger_instrument_id)
            .and_then(|instrument| instrument.tick_scheme())
            .and_then(|name| tick_scheme_rule_from_name(name.as_str()));

        let (new_trigger_px, new_limit_px) = match trailing_stop_calculate(
            price_increment,
            tick_scheme,
            order.trigger_price(),
            order,
            bid,
            ask,
            last,
        ) {
            Ok(pair) => pair,
            Err(e) => {
                log::warn!("Cannot calculate trailing-stop update: {e}");
                return;
            }
        };

        if new_trigger_px.is_none() && new_limit_px.is_none() {
            return;
        }

        let ts_now = self.clock.borrow().timestamp_ns();
        let update = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.quantity(),
            UUID4::new(),
            ts_now,
            ts_now,
            false,
            order.venue_order_id(),
            order.account_id(),
            new_limit_px,
            new_trigger_px,
            None,
            order.is_quote_quantity(),
            None,
        );
        let wrapped = OrderEventAny::Updated(update);

        *order = match self.cache.borrow_mut().update_order(&wrapped) {
            Ok(order) => order,
            Err(e) => {
                log::error!("Failed to apply order event: {e}");
                return;
            }
        };

        self.refresh_matching_core_entry(order, trigger_instrument_id);

        self.send_risk_event(wrapped);
    }

    fn resolve_trailing_stop_prices(
        &self,
        matching_core: &OrderMatchingCore,
        emulation_trigger: Option<TriggerType>,
    ) -> (Option<Price>, Option<Price>, Option<Price>) {
        let mut bid = matching_core.bid;
        let mut ask = matching_core.ask;
        let mut last = matching_core.last;
        if bid.is_none() || ask.is_none() || last.is_none() {
            let cache = self.cache.borrow();
            let instrument_id = matching_core.instrument_id;
            if let Some(q) = cache.quote(&instrument_id) {
                bid.get_or_insert(q.bid_price);
                ask.get_or_insert(q.ask_price);
            }

            if let Some(t) = cache.trade(&instrument_id) {
                last.get_or_insert(t.price);
            }
        }

        if emulation_trigger == Some(TriggerType::LastPrice) {
            bid = last;
            ask = last;
        }

        (bid, ask, last)
    }

    fn refresh_matching_core_entry(
        &mut self,
        order: &OrderAny,
        trigger_instrument_id: InstrumentId,
    ) {
        if let Some(matching_core) = self.matching_cores.get_mut(&trigger_instrument_id) {
            if let Err(e) = matching_core.delete_order(order.client_order_id()) {
                log::debug!("Cannot update trailing-stop match info: {e:?}");
            }

            let entry = matching_core_entry(order);
            matching_core.add_order(entry);
        }
    }

    /// Returns true if the trailing stop is (or has just become) activated.
    ///
    /// With no `activation_price` the order activates immediately at the current
    /// market price; otherwise it activates only once the market touches the
    /// activation price.
    fn maybe_activate_trailing_stop(
        &self,
        order: &mut OrderAny,
        bid: Option<Price>,
        ask: Option<Price>,
        last: Option<Price>,
    ) -> bool {
        let (is_activated, activation_price, trigger_type, order_side) = match order {
            OrderAny::TrailingStopMarket(inner) => (
                inner.is_activated,
                inner.activation_price,
                inner.trigger_type,
                inner.order_side(),
            ),
            OrderAny::TrailingStopLimit(inner) => (
                inner.is_activated,
                inner.activation_price,
                inner.trigger_type,
                inner.order_side(),
            ),
            _ => return true,
        };

        if is_activated {
            return true;
        }

        let activation_price = match (activation_price, order_side) {
            (Some(price), OrderSide::Buy) => ask.is_some_and(|ask| ask <= price).then_some(price),
            (Some(price), OrderSide::Sell) => bid.is_some_and(|bid| bid >= price).then_some(price),
            (None, _) if trigger_type == TriggerType::LastPrice => last,
            (None, OrderSide::Buy) => ask,
            (None, OrderSide::Sell) => bid,
        };

        let Some(activation_price) = activation_price else {
            return false;
        };

        Self::set_trailing_stop_activated(order, activation_price);
        self.cache
            .borrow_mut()
            .store_trailing_stop_activation(order.client_order_id(), activation_price);
        true
    }

    fn set_trailing_stop_activated(order: &mut OrderAny, activation_price: Price) {
        match order {
            OrderAny::TrailingStopMarket(inner) => {
                inner.activation_price = Some(activation_price);
                inner.set_activated();
            }
            OrderAny::TrailingStopLimit(inner) => {
                inner.activation_price = Some(activation_price);
                inner.set_activated();
            }
            _ => {}
        }
    }

    fn send_algo_command(&self, command: SubmitOrder, exec_algorithm_id: ExecAlgorithmId) {
        let id = command.strategy_id;
        log::info!("{id} {CMD}{SEND} {command}");

        let endpoint = format!("{exec_algorithm_id}.execute");
        msgbus::send_any(endpoint.into(), &TradingCommand::SubmitOrder(command));
    }

    fn send_risk_command(&self, command: TradingCommand) {
        log_cmd_send(&command);
        let endpoint = MessagingSwitchboard::risk_engine_queue_execute();
        msgbus::send_trading_command(endpoint, command);
    }

    fn send_exec_command(&self, command: TradingCommand) {
        log_cmd_send(&command);
        let endpoint = MessagingSwitchboard::exec_engine_queue_execute();
        msgbus::send_trading_command(endpoint, command);
    }

    fn send_risk_event(&self, event: OrderEventAny) {
        log_evt_send(&event);
        let endpoint = MessagingSwitchboard::risk_engine_process();
        msgbus::send_order_event(endpoint, event);
    }

    // Applies an event the emulator generated, then notifies the portfolio and the strategy
    fn apply_order_event(&self, event: &OrderEventAny) {
        if let Err(e) = self.cache.borrow_mut().update_order(event) {
            log::error!("Failed to apply order event: {e}");
            return;
        }

        self.send_portfolio_order_event(event.clone());
        publish_order_event(event);
    }

    fn send_portfolio_order_event(&self, event: OrderEventAny) {
        log_evt_send(&event);
        let endpoint = MessagingSwitchboard::portfolio_update_order();
        msgbus::send_order_event(endpoint, event);
    }

    fn send_data_command(&self, command: DataCommand) {
        log::info!("{CMD}{SEND} {command:?}");
        let endpoint = MessagingSwitchboard::data_engine_queue_execute();
        msgbus::send_data_command(endpoint, command);
    }

    fn deny_modify_command(&self, command: &ModifyOrder, reason: &str) {
        let ts_now = self.clock.borrow().timestamp_ns();

        let event = {
            let cache = self.cache.borrow();
            let order = cache.order(&command.client_order_id);
            let order = order.as_deref();

            let event = OrderModifyDenied::new(
                order.map_or(command.trader_id, Order::trader_id),
                order.map_or(command.strategy_id, Order::strategy_id),
                order.map_or(command.instrument_id, Order::instrument_id),
                command.client_order_id,
                reason.into(),
                UUID4::new(),
                ts_now,
                ts_now,
                order
                    .and_then(Order::venue_order_id)
                    .or(command.venue_order_id),
                order.and_then(Order::account_id),
                Some(command.command_id),
            );

            OrderEventAny::ModifyDenied(event)
        };

        self.apply_command_denied(&event);
    }

    fn deny_cancel_command(&self, command: &CancelOrder, reason: &str) {
        let ts_now = self.clock.borrow().timestamp_ns();

        let event = {
            let cache = self.cache.borrow();
            let order = cache.order(&command.client_order_id);
            let order = order.as_deref();

            let event = OrderCancelDenied::new(
                order.map_or(command.trader_id, Order::trader_id),
                order.map_or(command.strategy_id, Order::strategy_id),
                order.map_or(command.instrument_id, Order::instrument_id),
                command.client_order_id,
                reason.into(),
                UUID4::new(),
                ts_now,
                ts_now,
                order
                    .and_then(Order::venue_order_id)
                    .or(command.venue_order_id),
                order.and_then(Order::account_id),
                Some(command.command_id),
            );

            OrderEventAny::CancelDenied(event)
        };

        self.apply_command_denied(&event);
    }

    fn apply_command_denied(&self, event: &OrderEventAny) {
        if self.cache.borrow().order_exists(&event.client_order_id()) {
            self.apply_order_event(event);
        } else {
            publish_order_event(event);
        }
    }
}

#[derive(Clone, Copy)]
enum ReleaseType {
    Limit,
    Market,
}

impl ReleaseType {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Limit => "limit",
            Self::Market => "market",
        }
    }
}

fn publish_order_event(event: &OrderEventAny) {
    msgbus::publish_order_event(get_event_order_topic(event.strategy_id()), event);
    let topic = match event {
        OrderEventAny::Canceled(_) => get_order_canceled_topic(event.instrument_id()),
        OrderEventAny::ModifyDenied(_) => {
            msgbus::switchboard::get_order_modify_denied_topic(event.instrument_id())
        }
        OrderEventAny::CancelDenied(_) => {
            msgbus::switchboard::get_order_cancel_denied_topic(event.instrument_id())
        }
        _ => return,
    };

    msgbus::publish_order_event(topic, event);
}

fn seed_matching_core(core: &mut OrderMatchingCore, cache: &Cache, trigger: TriggerType) {
    if trigger == TriggerType::LastPrice {
        if core.last.is_none()
            && let Some(trade) = cache.trade(&core.instrument_id)
        {
            core.set_last_raw(trade.price);
        }
    } else if (core.bid.is_none() || core.ask.is_none())
        && let Some(quote) = cache.quote(&core.instrument_id)
    {
        core.set_bid_raw(quote.bid_price);
        core.set_ask_raw(quote.ask_price);
    }
}

fn match_emulated_order(core: &OrderMatchingCore, order: &RestingOrder) -> Option<MatchAction> {
    if order.is_limit() && order.trigger_type == Some(TriggerType::LastPrice) {
        core.is_touch_triggered_with_trigger_type(
            order.order_side,
            order.limit_price?,
            TriggerType::LastPrice,
        )
        .then_some(MatchAction::FillLimit(order.client_order_id))
    } else {
        core.match_order(order)
    }
}

fn matching_core_entry(order: &OrderAny) -> RestingOrder {
    let order_type = order.order_type();
    let is_activated = is_order_activated(order);
    let trigger_price = order.trigger_price();

    // A trailing limit must stay inert while it waits for its first trigger price
    let (trigger_price, limit_price) =
        if is_trailing_stop(order_type) && (!is_activated || trigger_price.is_none()) {
            (None, None)
        } else {
            (trigger_price, order.price())
        };

    RestingOrder::new_with_trigger_type(
        order.client_order_id(),
        order.order_side(),
        order_type,
        order.emulation_trigger(),
        trigger_price,
        limit_price,
        is_activated,
    )
}

fn trigger_instrument_id(order: &OrderAny) -> InstrumentId {
    order
        .trigger_instrument_id()
        .unwrap_or_else(|| order.instrument_id())
}

const fn is_trailing_stop(order_type: OrderType) -> bool {
    matches!(
        order_type,
        OrderType::TrailingStopMarket | OrderType::TrailingStopLimit
    )
}

fn is_order_activated(order: &OrderAny) -> bool {
    match order {
        OrderAny::TrailingStopMarket(o) => o.is_activated,
        OrderAny::TrailingStopLimit(o) => o.is_activated,
        _ => true,
    }
}

fn log_cmd_send(command: &TradingCommand) {
    if let Some(id) = command.strategy_id() {
        log::info!("{id} {CMD}{SEND} {command}");
    } else {
        log::info!("{CMD}{SEND} {command}");
    }
}

fn log_evt_send(event: &OrderEventAny) {
    let id = event.strategy_id();
    log::info!("{id} {EVT}{SEND} {event}");
}

#[cfg(test)]
#[path = "../../tests/common/order_emulator.rs"]
mod fixtures;

#[cfg(test)]
mod tests {
    use nautilus_common::{
        messages::data::{DataCommand, UnsubscribeCommand},
        msgbus::{
            MessagingSwitchboard,
            stubs::{
                TypedIntoMessageSavingHandler, get_any_saving_handler,
                get_typed_into_message_saving_handler,
            },
        },
    };
    use nautilus_core::UUID4;
    use nautilus_model::{
        data::{OrderBookDelta, OrderBookDeltas},
        enums::{BookType, OmsType, OrderSide, OrderType, TrailingOffsetType, TriggerType},
        events::OrderFilled,
        identifiers::{ClientOrderId, TradeId, VenueOrderId},
        instruments::{CryptoPerpetual, Instrument, InstrumentAny},
        orderbook::OrderBook,
        orders::{OrderTestBuilder, stubs::OrderFilledTestBuilder},
        position::Position,
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use ustr::Ustr;

    use super::{fixtures::*, *};
    use crate::reconciliation::{RECONCILIATION_ORDER_TAG, SNAPSHOT_COVERING_FILL_ID};

    fn create_stop_limit_order(instrument: &CryptoPerpetual, trigger: TriggerType) -> OrderAny {
        OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .price(Price::from("5100.00"))
            .trigger_price(Price::from("5100.00"))
            .quantity(Quantity::from(1))
            .emulation_trigger(trigger)
            .build()
    }

    #[derive(Clone, Copy)]
    enum ParentFill {
        Applied,
        Reconciled(Option<UUID4>),
        OrderOnly(UUID4),
    }

    impl ParentFill {
        fn apply(self, fill: &mut OrderFilled) {
            if matches!(self, Self::OrderOnly(_)) {
                fill.position_id = None;
            }

            fill.reconciliation = !matches!(self, Self::Applied);

            if let Self::Reconciled(Some(covering_fill_id)) | Self::OrderOnly(covering_fill_id) =
                self
            {
                fill.info.get_or_insert_with(Default::default).insert(
                    Ustr::from(SNAPSHOT_COVERING_FILL_ID),
                    Ustr::from(covering_fill_id.as_str()),
                );
            }
        }
    }

    #[rstest]
    fn test_dispatch_manager_publish_initialized_publishes_order_event(
        instrument: CryptoPerpetual,
    ) {
        let (_clock, _cache, emulator) = create_emulator();
        let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
        let strategy_id = order.strategy_id();
        let client_order_id = order.client_order_id();
        let event = OrderEventAny::Initialized(order.init_event().clone());
        let (order_handler, order_events) = subscribe_order_topic(strategy_id);

        emulator
            .borrow_mut()
            .dispatch_manager_action(OrderManagerAction::PublishInitialized(event));
        msgbus::unsubscribe_order_events(
            format!("events.order.{strategy_id}").into(),
            &order_handler,
        );
        let order_events = order_events.borrow();

        assert_eq!(order_events.len(), 1);
        assert!(matches!(
            &order_events[0],
            OrderEventAny::Initialized(event) if event.client_order_id == client_order_id
        ));
    }

    #[rstest]
    fn test_dispatch_manager_submit_to_emulator_applies_emulated_event(
        instrument: CryptoPerpetual,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        let risk_events = register_risk_event_handler("RiskEngine.process.dispatch_emulated");
        add_instrument_to_cache(&cache, &instrument);
        let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());

        emulator
            .borrow_mut()
            .dispatch_manager_action(OrderManagerAction::SubmitToEmulator(command));
        let cache = cache.borrow();
        let cached_order = cache.order(&client_order_id).unwrap();
        let risk_events = risk_events.get_messages();

        assert_eq!(cached_order.status(), OrderStatus::Emulated);
        assert_eq!(risk_events.len(), 1);
        assert!(matches!(risk_events[0], OrderEventAny::Emulated(_)));
    }

    #[rstest]
    fn test_dispatch_manager_submit_to_risk_uses_risk_queue(instrument: CryptoPerpetual) {
        let (_clock, _cache, emulator) = create_emulator();
        let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        let order = create_stop_market_order(&instrument, TriggerType::Default);
        let command = create_submit_order(&instrument, &order);
        let client_order_id = command.client_order_id;

        emulator
            .borrow_mut()
            .dispatch_manager_action(OrderManagerAction::SubmitToRisk(command));

        let messages = messages.get_messages();
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            messages.first(),
            Some(TradingCommand::SubmitOrder(command))
                if command.client_order_id == client_order_id
        ));
    }

    #[rstest]
    fn test_dispatch_manager_submit_to_algorithm_uses_dynamic_endpoint(
        instrument: CryptoPerpetual,
    ) {
        let (_clock, _cache, emulator) = create_emulator();
        let exec_algorithm_id = ExecAlgorithmId::from("ALG-001");
        let endpoint = format!("{exec_algorithm_id}.execute");
        let (handler, messages) =
            get_any_saving_handler::<TradingCommand>(Some(Ustr::from("ALG-001.execute")));
        msgbus::register_any(endpoint.into(), handler);
        let order = create_stop_market_order(&instrument, TriggerType::Default);
        let command = create_submit_order(&instrument, &order);
        let client_order_id = command.client_order_id;

        emulator
            .borrow_mut()
            .dispatch_manager_action(OrderManagerAction::SubmitToAlgorithm {
                command,
                exec_algorithm_id,
            });

        let messages = messages.get_messages();
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            messages.first(),
            Some(TradingCommand::SubmitOrder(command))
                if command.client_order_id == client_order_id
        ));
    }

    #[rstest]
    fn test_dispatch_manager_cancel_local_applies_and_publishes_event(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        let portfolio_events =
            register_portfolio_event_handler("Portfolio.update_order.dispatch_canceled");
        let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
        let client_order_id = order.client_order_id();
        let strategy_id = order.strategy_id();
        let instrument_id = order.instrument_id();
        let command = create_submit_order(&instrument, &order);
        let (order_handler, order_events) = subscribe_order_topic(strategy_id);
        let (cancel_handler, cancel_events) = subscribe_order_cancel_topic(instrument_id);
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        emulator.borrow_mut().cache_submit_order_command(command);

        emulator
            .borrow_mut()
            .dispatch_manager_action(OrderManagerAction::CancelLocal(order));
        msgbus::unsubscribe_order_events(get_event_order_topic(strategy_id).into(), &order_handler);
        msgbus::unsubscribe_order_events(
            get_order_canceled_topic(instrument_id).into(),
            &cancel_handler,
        );
        let cached_order = cache
            .borrow()
            .order(&client_order_id)
            .map(|order| order.clone())
            .unwrap();
        let portfolio_events = portfolio_events.get_messages();
        let order_events = order_events.borrow();
        let cancel_events = cancel_events.borrow();
        let commands = emulator.borrow().get_submit_order_commands();

        assert_eq!(cached_order.status(), OrderStatus::Canceled);
        assert_eq!(portfolio_events.len(), 1);
        assert_eq!(order_events.len(), 1);
        assert_eq!(cancel_events.len(), 1);
        assert!(matches!(
            &portfolio_events[0],
            OrderEventAny::Canceled(event) if event.client_order_id == client_order_id
        ));
        assert_eq!(order_events[0].client_order_id(), client_order_id);
        assert_eq!(cancel_events[0].client_order_id(), client_order_id);
        assert!(!commands.contains_key(&client_order_id));
    }

    #[rstest]
    fn test_dispatch_manager_modify_local_quantity_updates_order(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        let risk_events = register_risk_event_handler("RiskEngine.process.dispatch_updated");
        let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
        let client_order_id = order.client_order_id();
        let quantity = Quantity::from(2);
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        emulator
            .borrow_mut()
            .dispatch_manager_action(OrderManagerAction::ModifyLocalQuantity { order, quantity });
        let cache = cache.borrow();
        let cached_order = cache.order(&client_order_id).unwrap();
        let risk_events = risk_events.get_messages();

        assert_eq!(cached_order.quantity(), quantity);
        assert_eq!(risk_events.len(), 1);
        assert!(matches!(
            &risk_events[0],
            OrderEventAny::Updated(event) if event.client_order_id == client_order_id
        ));
    }

    #[rstest]
    fn test_create_matching_core(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        add_instrument_to_cache(&cache, &instrument);

        emulator
            .borrow_mut()
            .get_or_create_matching_core(instrument.id(), TriggerType::BidAsk)
            .unwrap();

        assert!(
            emulator
                .borrow()
                .get_matching_core(&instrument.id())
                .is_some()
        );
    }

    #[rstest]
    fn test_reset_unsubscribes_market_data_and_clears_state(
        instrument: CryptoPerpetual,
        #[values(false, true)] reregister: bool,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        let data_commands = register_data_command_handler("DataEngine.queue_execute.reset");
        add_instrument_to_cache(&cache, &instrument);
        let quote_order = create_stop_market_order(&instrument, TriggerType::BidAsk);
        let mut quote_command = create_submit_order(&instrument, &quote_order);
        quote_command.position_id = Some(PositionId::from("P-RESET"));
        let trade_order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-RESET-TRADE"))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("5100.00"))
            .quantity(Quantity::from(1))
            .emulation_trigger(TriggerType::LastPrice)
            .build();
        let mut trade_command = create_submit_order(&instrument, &trade_order);
        trade_command.position_id = quote_command.position_id;
        cache
            .borrow_mut()
            .add_order(quote_order, None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .add_order(trade_order, None, None, false)
            .unwrap();
        emulator
            .borrow_mut()
            .cache_submit_order_command(quote_command.clone());
        emulator.borrow_mut().handle_submit_order(&quote_command);
        emulator
            .borrow_mut()
            .cache_submit_order_command(trade_command.clone());
        emulator.borrow_mut().handle_submit_order(&trade_command);
        data_commands.clear();

        assert_eq!(emulator.borrow().subscribed_strategy_count(), 1);
        assert_eq!(emulator.borrow().monitored_position_count(), 1);

        if reregister {
            OrderEmulator::register_msgbus_handlers(&emulator);
        }

        emulator.borrow_mut().reset();
        let commands = data_commands.get_messages();
        let emulator_ref = emulator.borrow();

        assert!(emulator_ref.subscribed_quotes().is_empty());
        assert!(emulator_ref.subscribed_trades().is_empty());
        assert!(emulator_ref.subscribed_strategies.is_empty());
        assert!(emulator_ref.monitored_positions.is_empty());
        assert!(emulator_ref.quote_handlers.is_empty());
        assert!(emulator_ref.trade_handlers.is_empty());
        assert!(emulator_ref.get_submit_order_commands().is_empty());
        assert!(emulator_ref.get_matching_core(&instrument.id()).is_none());
        assert!(commands.iter().any(|command| matches!(
            command,
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command))
                if command.instrument_ids == [instrument.id()]
        )));
        assert!(commands.iter().any(|command| matches!(
            command,
            DataCommand::Unsubscribe(UnsubscribeCommand::Trades(command))
                if command.instrument_ids == [instrument.id()]
        )));

        drop(emulator_ref);
        emulator
            .borrow_mut()
            .get_or_create_matching_core(instrument.id(), TriggerType::BidAsk)
            .unwrap();
        let quote = create_quote_tick(&instrument, "5060.00", "5070.00");
        let trade = create_trade_tick(&instrument, "5065.00");
        msgbus::publish_quote(get_quotes_topic(instrument.id()), &quote);
        msgbus::publish_trade(get_trades_topic(instrument.id()), &trade);
        let core = emulator
            .borrow()
            .get_matching_core(&instrument.id())
            .unwrap();
        assert_eq!(core.bid, None);
        assert_eq!(core.ask, None);
        assert_eq!(core.last, None);
    }

    #[rstest]
    fn test_submit_order_releases_when_immediately_triggered(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        let risk_events =
            register_risk_event_handler("RiskEngine.process.submit_immediately_triggered");
        add_instrument_to_cache(&cache, &instrument);
        let mut core = OrderMatchingCore::new(instrument.id(), instrument.price_increment());
        core.set_bid_raw(Price::from("5099.00"));
        core.set_ask_raw(Price::from("5101.00"));
        emulator
            .borrow_mut()
            .matching_cores
            .insert(instrument.id(), core);
        let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator.borrow_mut().handle_submit_order(&command);

        let cache = cache.borrow();
        let cached_order = cache.order(&client_order_id).unwrap();
        let emulator = emulator.borrow();
        let matching_core = emulator.get_matching_core(&instrument.id()).unwrap();
        let risk_events = risk_events.get_messages();
        assert_eq!(cached_order.status(), OrderStatus::Released);
        assert_eq!(cached_order.order_type(), OrderType::Market);
        assert!(!matching_core.order_exists(client_order_id));
        assert_eq!(emulator.subscribed_strategy_count(), 1);
        assert!(
            !emulator
                .get_submit_order_commands()
                .contains_key(&client_order_id)
        );
        assert_eq!(risk_events.len(), 1);
        assert!(matches!(
            &risk_events[0],
            OrderEventAny::Released(event) if event.client_order_id == client_order_id
        ));
    }

    #[rstest]
    #[case(TriggerType::Default, Some("5099.00"), Some("5101.00"), None)]
    #[case(TriggerType::BidAsk, Some("5099.00"), Some("5101.00"), None)]
    #[case(TriggerType::LastPrice, None, None, Some("5098.00"))]
    fn test_create_matching_core_seeds_cached_prices(
        instrument: CryptoPerpetual,
        #[case] emulation_trigger: TriggerType,
        #[case] expected_bid: Option<&str>,
        #[case] expected_ask: Option<&str>,
        #[case] expected_last: Option<&str>,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        add_instrument_to_cache(&cache, &instrument);
        cache
            .borrow_mut()
            .add_quote(create_quote_tick(&instrument, "5099.00", "5101.00"))
            .unwrap();
        cache
            .borrow_mut()
            .add_trade(create_trade_tick(&instrument, "5098.00"))
            .unwrap();

        let core = emulator
            .borrow_mut()
            .get_or_create_matching_core(instrument.id(), emulation_trigger)
            .unwrap();

        let emulator = emulator.borrow();
        let stored_core = emulator.get_matching_core(&instrument.id()).unwrap();
        assert_eq!(core.bid, expected_bid.map(Price::from));
        assert_eq!(core.ask, expected_ask.map(Price::from));
        assert_eq!(core.last, expected_last.map(Price::from));
        assert_eq!(stored_core.bid, core.bid);
        assert_eq!(stored_core.ask, core.ask);
        assert_eq!(stored_core.last, core.last);
    }

    #[rstest]
    fn test_submit_limit_order_releases_when_immediately_fillable(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        let risk_events =
            register_risk_event_handler("RiskEngine.process.submit_immediately_fillable");
        add_instrument_to_cache(&cache, &instrument);
        let mut core = OrderMatchingCore::new(instrument.id(), instrument.price_increment());
        core.set_bid_raw(Price::from("5099.00"));
        core.set_ask_raw(Price::from("5101.00"));
        emulator
            .borrow_mut()
            .matching_cores
            .insert(instrument.id(), core);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .price(Price::from("5101.00"))
            .quantity(Quantity::from(1))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator.borrow_mut().handle_submit_order(&command);

        let cache = cache.borrow();
        let cached_order = cache.order(&client_order_id).unwrap();
        let emulator = emulator.borrow();
        let matching_core = emulator.get_matching_core(&instrument.id()).unwrap();
        let risk_events = risk_events.get_messages();
        assert_eq!(cached_order.status(), OrderStatus::Released);
        assert_eq!(cached_order.order_type(), OrderType::Market);
        assert!(!matching_core.order_exists(client_order_id));
        assert!(
            !emulator
                .get_submit_order_commands()
                .contains_key(&client_order_id)
        );
        assert_eq!(risk_events.len(), 1);
        assert!(matches!(
            &risk_events[0],
            OrderEventAny::Released(event) if event.client_order_id == client_order_id
        ));
    }

    #[rstest]
    fn test_modify_order_releases_when_updated_trigger_matches(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        let risk_events =
            register_risk_event_handler("RiskEngine.process.modify_immediately_triggered");
        add_instrument_to_cache(&cache, &instrument);
        let mut core = OrderMatchingCore::new(instrument.id(), instrument.price_increment());
        core.set_bid_raw(Price::from("5099.00"));
        core.set_ask_raw(Price::from("5101.00"));
        emulator
            .borrow_mut()
            .matching_cores
            .insert(instrument.id(), core);
        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .trigger_price(Price::from("5200.00"))
            .quantity(Quantity::from(1))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        emulator.borrow_mut().handle_submit_order(&command);
        risk_events.clear();
        let exec_events = register_exec_event_handler(
            cache.clone(),
            "ExecEngine.process.modify_immediately_triggered",
        );
        let portfolio_events =
            register_portfolio_event_handler("Portfolio.modify_immediately_triggered");

        let modify = ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            instrument.id(),
            client_order_id,
            None,
            None,
            None,
            Some(Price::from("5100.00")),
            UUID4::new(),
            0.into(),
            None,
            None,
            None,
        );

        emulator.borrow_mut().handle_modify_order(&modify);

        let cache = cache.borrow();
        let cached_order = cache.order(&client_order_id).unwrap();
        let emulator = emulator.borrow();
        let matching_core = emulator.get_matching_core(&instrument.id()).unwrap();
        let portfolio_events = portfolio_events.get_messages();
        let risk_events = risk_events.get_messages();
        assert_eq!(cached_order.status(), OrderStatus::Released);
        assert_eq!(cached_order.order_type(), OrderType::Market);
        assert!(!matching_core.order_exists(client_order_id));
        assert!(
            !emulator
                .get_submit_order_commands()
                .contains_key(&client_order_id)
        );
        assert!(exec_events.get_messages().is_empty());
        assert_eq!(portfolio_events.len(), 1);
        assert!(matches!(
            &portfolio_events[0],
            OrderEventAny::Updated(event) if event.client_order_id == client_order_id
        ));
        assert_eq!(risk_events.len(), 1);
        assert!(matches!(
            &risk_events[0],
            OrderEventAny::Released(event) if event.client_order_id == client_order_id
        ));
    }

    #[rstest]
    fn test_fill_market_order_applies_released_event_to_cache(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        let risk_events = register_risk_event_handler("RiskEngine.process.released");
        add_instrument_to_cache(&cache, &instrument);
        let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
        let client_order_id = order.client_order_id();
        let strategy_id = order.strategy_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);
        risk_events.clear();
        let (order_handler, order_events) = subscribe_order_topic(strategy_id);

        {
            let mut emulator = emulator.borrow_mut();
            emulator
                .matching_cores
                .get_mut(&instrument.id())
                .unwrap()
                .set_ask_raw(Price::from("5100.00"));
            emulator.fill_market_order(client_order_id);
        }

        msgbus::unsubscribe_order_events(
            format!("events.order.{strategy_id}").into(),
            &order_handler,
        );
        let cache = cache.borrow();
        let cached_order = cache.order(&client_order_id).unwrap();
        let risk_events = risk_events.get_messages();
        let order_events = order_events.borrow();

        assert_eq!(cached_order.status(), OrderStatus::Released);
        assert_eq!(risk_events.len(), 1);
        assert!(matches!(risk_events[0], OrderEventAny::Released(_)));
        assert_eq!(order_events.len(), 2);
        assert!(matches!(order_events[0], OrderEventAny::Initialized(_)));
        assert!(matches!(order_events[1], OrderEventAny::Released(_)));
    }

    #[rstest]
    fn test_fill_limit_order_publishes_transformed_initialized_before_released(
        instrument: CryptoPerpetual,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        let risk_events = register_risk_event_handler("RiskEngine.process.limit_released");
        add_instrument_to_cache(&cache, &instrument);
        let order = create_stop_limit_order(&instrument, TriggerType::BidAsk);
        let client_order_id = order.client_order_id();
        let strategy_id = order.strategy_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);
        risk_events.clear();
        let (order_handler, order_events) = subscribe_order_topic(strategy_id);

        {
            let mut emulator = emulator.borrow_mut();
            emulator
                .matching_cores
                .get_mut(&instrument.id())
                .unwrap()
                .set_ask_raw(Price::from("5100.00"));
            emulator.fill_limit_order(client_order_id);
        }

        msgbus::unsubscribe_order_events(
            format!("events.order.{strategy_id}").into(),
            &order_handler,
        );
        let cache = cache.borrow();
        let cached_order = cache.order(&client_order_id).unwrap();
        let risk_events = risk_events.get_messages();
        let order_events = order_events.borrow();

        assert_eq!(cached_order.status(), OrderStatus::Released);
        assert_eq!(risk_events.len(), 1);
        assert!(matches!(risk_events[0], OrderEventAny::Released(_)));
        assert_eq!(order_events.len(), 2);
        assert!(matches!(order_events[0], OrderEventAny::Initialized(_)));
        assert!(matches!(order_events[1], OrderEventAny::Released(_)));
    }

    #[rstest]
    fn test_release_without_market_data_retains_command_and_retries(
        instrument: CryptoPerpetual,
        #[values(OrderType::StopLimit, OrderType::StopMarket, OrderType::Limit)]
        order_type: OrderType,
        #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
        #[values(false, true)] use_algorithm: bool,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        let risk_events = register_risk_event_handler("RiskEngine.process.release_retry");
        let risk_commands = register_risk_command_handler("RiskEngine.queue_execute.release_retry");
        let endpoint = Ustr::from("ALG-RETRY.execute");
        let (handler, algo_commands) = get_any_saving_handler::<TradingCommand>(Some(endpoint));
        msgbus::register_any(endpoint.into(), handler);
        add_instrument_to_cache(&cache, &instrument);
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(instrument.id())
            .side(side)
            .price(match side {
                OrderSide::Buy => Price::from("5102.00"),
                OrderSide::Sell => Price::from("5098.00"),
            })
            .trigger_price(Price::from("5100.00"))
            .quantity(Quantity::from(3))
            .emulation_trigger(TriggerType::BidAsk);

        if use_algorithm {
            builder
                .exec_algorithm_id(ExecAlgorithmId::from("ALG-RETRY"))
                .exec_spawn_id(ClientOrderId::from("O-SPAWN-RETRY"));
        }

        let order = builder.build();
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        emulator.borrow_mut().handle_submit_order(&command);
        let held_order = cache.borrow().order(&client_order_id).unwrap().clone();
        let held_entry = *emulator
            .borrow()
            .get_matching_core(&instrument.id())
            .unwrap()
            .get_order(client_order_id)
            .unwrap();
        risk_events.clear();
        let (order_handler, order_events) = subscribe_order_topic(order.strategy_id());

        {
            let mut emulator = emulator.borrow_mut();
            let core = emulator.matching_cores.get_mut(&instrument.id()).unwrap();

            // The opposite quote side cannot supply the release price
            match side {
                OrderSide::Buy => core.set_bid_raw(Price::from("5099.00")),
                OrderSide::Sell => core.set_ask_raw(Price::from("5101.00")),
            }

            match order_type {
                OrderType::StopMarket => emulator.fill_market_order(client_order_id),
                _ => emulator.fill_limit_order(client_order_id),
            }
        }

        {
            let emulator = emulator.borrow();
            let cache = cache.borrow();
            let cached_order = cache.order(&client_order_id).unwrap();
            assert_eq!(cached_order.status(), OrderStatus::Emulated);
            assert_eq!(cached_order.order_type(), order_type);
            assert_eq!(cached_order.events(), held_order.events());
            assert_eq!(
                emulator.get_submit_order_commands().get(&client_order_id),
                Some(&command),
            );
            assert_eq!(
                emulator
                    .get_matching_core(&instrument.id())
                    .unwrap()
                    .get_order(client_order_id),
                Some(&held_entry),
            );
            assert!(risk_events.get_messages().is_empty());
            assert!(order_events.borrow().is_empty());
            assert!(risk_commands.get_messages().is_empty());
            assert!(algo_commands.get_messages().is_empty());
        }

        let quote = create_quote_tick(&instrument, "5099.00", "5101.00");
        emulator.borrow_mut().on_quote_tick(quote);
        emulator.borrow_mut().on_quote_tick(quote);
        msgbus::unsubscribe_order_events(
            format!("events.order.{}", order.strategy_id()).into(),
            &order_handler,
        );
        let risk_commands = risk_commands.get_messages();
        let algo_commands = algo_commands.get_messages();
        let (commands, other_commands) = if use_algorithm {
            (&algo_commands, &risk_commands)
        } else {
            (&risk_commands, &algo_commands)
        };

        let [TradingCommand::SubmitOrder(released_command)] = commands.as_slice() else {
            panic!("Expected one released SubmitOrder, was {commands:?}");
        };

        let emulator = emulator.borrow();
        let cache = cache.borrow();
        let cached_order = cache.order(&client_order_id).unwrap();
        let events = cached_order.events();
        let order_events = order_events.borrow();
        let mut expected_command = command;
        expected_command.order_init = OrderInitialized::from(&*cached_order);

        let released_price = match side {
            OrderSide::Buy => Price::from("5101.00"),
            OrderSide::Sell => Price::from("5099.00"),
        };

        assert_eq!(cached_order.status(), OrderStatus::Released);
        assert_eq!(
            cached_order.order_type(),
            match order_type {
                OrderType::StopLimit => OrderType::Limit,
                _ => OrderType::Market,
            },
        );
        assert_eq!(cached_order.emulation_trigger(), None);
        assert_eq!(&events[..held_order.event_count()], held_order.events());
        assert_eq!(events.len(), held_order.event_count() + 2);
        assert_eq!(
            order_events.as_slice(),
            [
                OrderEventAny::Initialized(released_command.order_init.clone()),
                cached_order.last_event().clone(),
            ],
        );
        assert!(matches!(
            cached_order.last_event(),
            OrderEventAny::Released(event) if event.released_price == released_price
        ));
        assert_eq!(
            risk_events.get_messages(),
            [cached_order.last_event().clone()]
        );
        assert_eq!(released_command, &expected_command);
        assert!(other_commands.is_empty());
        assert!(emulator.get_submit_order_commands().is_empty());
        assert_eq!(
            emulator
                .get_matching_core(&instrument.id())
                .unwrap()
                .get_order(client_order_id),
            None,
        );
    }

    #[rstest]
    fn test_fill_limit_order_without_command_retains_order(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        let risk_commands = register_risk_command_handler("RiskEngine.queue_execute.no_command");
        add_instrument_to_cache(&cache, &instrument);
        let order = create_stop_limit_order(&instrument, TriggerType::BidAsk);
        let client_order_id = order.client_order_id();
        submit_to_emulator(&cache, &emulator, &instrument, &order);
        let held_order = cache.borrow().order(&client_order_id).unwrap().clone();
        let mut emulator = emulator.borrow_mut();
        let command = emulator
            .manager
            .pop_submit_order_command(client_order_id)
            .unwrap();
        emulator
            .matching_cores
            .get_mut(&instrument.id())
            .unwrap()
            .set_ask_raw(Price::from("5101.00"));

        emulator.fill_limit_order(client_order_id);

        let cache = cache.borrow();
        let cached_order = cache.order(&client_order_id).unwrap();
        assert_eq!(command.client_order_id, client_order_id);
        assert_eq!(cached_order.status(), OrderStatus::Emulated);
        assert_eq!(cached_order.order_type(), OrderType::StopLimit);
        assert_eq!(cached_order.events(), held_order.events());
        assert!(
            emulator
                .get_matching_core(&instrument.id())
                .unwrap()
                .order_exists(client_order_id)
        );
        assert!(risk_commands.get_messages().is_empty());
    }

    #[rstest]
    #[should_panic(expected = "invalid operation `fill_market_order` with no command")]
    fn test_fill_market_order_without_command_panics(
        instrument: CryptoPerpetual,
        #[values(OrderType::StopMarket, OrderType::Limit)] order_type: OrderType,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        add_instrument_to_cache(&cache, &instrument);
        let order = OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .price(Price::from("5102.00"))
            .trigger_price(Price::from("5100.00"))
            .quantity(Quantity::from(3))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();
        submit_to_emulator(&cache, &emulator, &instrument, &order);
        let mut emulator = emulator.borrow_mut();
        emulator
            .manager
            .pop_submit_order_command(client_order_id)
            .unwrap();
        emulator
            .matching_cores
            .get_mut(&instrument.id())
            .unwrap()
            .set_ask_raw(Price::from("5101.00"));

        match order_type {
            OrderType::Limit => emulator.fill_limit_order(client_order_id),
            _ => emulator.fill_market_order(client_order_id),
        }
    }

    #[rstest]
    fn test_trailing_stop_waits_for_activation_price(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        let risk_events = register_risk_event_handler("RiskEngine.process.trailing_activation");
        let (handler, risk_commands): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        add_instrument_to_cache(&cache, &instrument);

        let mut core = OrderMatchingCore::new(instrument.id(), instrument.price_increment());
        core.set_bid_raw(Price::from("5000.00"));
        core.set_ask_raw(Price::from("5001.00"));
        emulator
            .borrow_mut()
            .matching_cores
            .insert(instrument.id(), core);

        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-TRAILING-1"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .activation_price(Price::from("5050.00"))
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);

        {
            let cache = cache.borrow();
            let cached = cache.order(&client_order_id).unwrap();
            let is_activated = match &*cached {
                OrderAny::TrailingStopMarket(o) => o.is_activated,
                _ => panic!("expected trailing stop market order"),
            };
            assert!(
                !is_activated,
                "must not activate before the activation price trades"
            );
            assert!(cached.trigger_price().is_none());
        }
        assert!(
            !risk_events
                .get_messages()
                .iter()
                .any(|e| matches!(e, OrderEventAny::Updated(_))),
            "no trailing update before activation"
        );

        // Market rallies through the 5050 activation price: activates and starts trailing
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "5055.00", "5056.00"));

        {
            let cache = cache.borrow();
            let cached = cache.order(&client_order_id).unwrap();
            let is_activated = match &*cached {
                OrderAny::TrailingStopMarket(o) => o.is_activated,
                _ => panic!("expected trailing stop market order"),
            };
            assert!(is_activated);
            assert_eq!(cached.trigger_price(), Some(Price::from("5045.00")));
        }

        assert!(risk_commands.get_messages().is_empty());

        // Market falls through the trailed trigger: order releases
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "5044.00", "5045.00"));

        let commands = risk_commands.get_messages();
        assert_eq!(commands.len(), 1);
        assert!(matches!(
            &commands[0],
            TradingCommand::SubmitOrder(command) if command.client_order_id == client_order_id
        ));
    }

    #[rstest]
    fn test_pending_activation_trailing_stop_limit_not_matched_as_plain_limit(
        instrument: CryptoPerpetual,
        #[values(false, true)] modified: bool,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        let (handler, risk_commands): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        add_instrument_to_cache(&cache, &instrument);

        // Market is already through the limit price, but below the activation price
        let mut core = OrderMatchingCore::new(instrument.id(), instrument.price_increment());
        core.set_bid_raw(Price::from("5000.00"));
        core.set_ask_raw(Price::from("5001.00"));
        emulator
            .borrow_mut()
            .matching_cores
            .insert(instrument.id(), core);

        let order = OrderTestBuilder::new(OrderType::TrailingStopLimit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-TRAILING-LIMIT-1"))
            .side(OrderSide::Sell)
            .price(Price::from("4990.00"))
            .quantity(Quantity::from(1))
            .activation_price(Price::from("5050.00"))
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .limit_offset(dec!(5))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);

        let trigger_price = modified.then(|| Price::from("4995.00"));

        if modified {
            let modify = ModifyOrder::new(
                command.trader_id,
                None,
                command.strategy_id,
                instrument.id(),
                client_order_id,
                None,
                None,
                None,
                trigger_price,
                UUID4::new(),
                0.into(),
                None,
                None,
                None,
            );
            emulator.borrow_mut().handle_modify_order(&modify);
        }

        // The market falls below where the trailed trigger would sit (4990)
        // while staying below the 5050 activation price: must not release.
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "4985.00", "4986.00"));

        assert!(risk_commands.get_messages().is_empty());
        assert!(
            emulator
                .borrow()
                .get_submit_order_commands()
                .contains_key(&client_order_id),
            "order must remain held by the emulator before activation"
        );
        assert_eq!(
            cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .trigger_price(),
            trigger_price
        );
    }

    #[rstest]
    fn test_trailing_stop_with_preset_trigger_activates_and_triggers(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        let (handler, risk_commands): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        add_instrument_to_cache(&cache, &instrument);

        let mut core = OrderMatchingCore::new(instrument.id(), instrument.price_increment());
        core.set_bid_raw(Price::from("5000.00"));
        core.set_ask_raw(Price::from("5001.00"));
        emulator
            .borrow_mut()
            .matching_cores
            .insert(instrument.id(), core);

        // Both prices preset: the 5045 trigger must stay inert until 5050 activates
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-TRAILING-2"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .trigger_price(Price::from("5045.00"))
            .activation_price(Price::from("5050.00"))
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);

        assert!(
            risk_commands.get_messages().is_empty(),
            "preset trigger must not release before activation"
        );

        // Rally touches the 5050 activation price; the trailed candidate does
        // not improve on the preset trigger, so no price update is emitted.
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "5055.00", "5056.00"));

        assert!(risk_commands.get_messages().is_empty());

        // Bid falls through the preset trigger: the order must release
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "5044.00", "5045.00"));

        let commands = risk_commands.get_messages();
        assert_eq!(commands.len(), 1);
        assert!(matches!(
            &commands[0],
            TradingCommand::SubmitOrder(command) if command.client_order_id == client_order_id
        ));
    }

    #[rstest]
    fn test_trailing_stop_activates_despite_trailing_calculate_error(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        let (handler, risk_commands): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        add_instrument_to_cache(&cache, &instrument);

        // Quote-only data: `LastOrBidAsk` trailing calculation errors without a last
        let mut core = OrderMatchingCore::new(instrument.id(), instrument.price_increment());
        core.set_bid_raw(Price::from("5000.00"));
        core.set_ask_raw(Price::from("5001.00"));
        emulator
            .borrow_mut()
            .matching_cores
            .insert(instrument.id(), core);

        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-TRAILING-3"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .trigger_price(Price::from("5045.00"))
            .trigger_type(TriggerType::LastOrBidAsk)
            .activation_price(Price::from("5050.00"))
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);

        // Activation touches while the trailing calculation errors: the preset
        // trigger must still be honored once the market crosses it.
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "5055.00", "5056.00"));
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "5044.00", "5045.00"));

        let commands = risk_commands.get_messages();
        assert_eq!(commands.len(), 1);
        assert!(matches!(
            &commands[0],
            TradingCommand::SubmitOrder(command) if command.client_order_id == client_order_id
        ));
    }

    #[rstest]
    fn test_basis_point_trailing_stop_limit_releases_on_price_increment(
        mut instrument: CryptoPerpetual,
    ) {
        instrument.price_increment = Price::from("0.25");
        let (_clock, cache, emulator) = create_emulator();
        let (handler, risk_commands): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        add_instrument_to_cache(&cache, &instrument);

        let mut core = OrderMatchingCore::new(instrument.id(), instrument.price_increment());
        core.set_bid_raw(Price::from("1500.00"));
        core.set_ask_raw(Price::from("1500.25"));
        emulator
            .borrow_mut()
            .matching_cores
            .insert(instrument.id(), core);

        let order = OrderTestBuilder::new(OrderType::TrailingStopLimit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-TRAILING-LIMIT-BPS"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .trigger_type(TriggerType::BidAsk)
            .trailing_offset(dec!(33))
            .limit_offset(dec!(37))
            .trailing_offset_type(TrailingOffsetType::BasisPoints)
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "1500.00", "1500.25"));

        // From the 1500.00 bid, 33 bps is 1495.05 and 37 bps is 1494.45, both between increments
        let trailed_trigger = cache
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .trigger_price();
        let trailed_price = cache.borrow().order(&client_order_id).unwrap().price();

        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "1494.00", "1494.25"));

        assert_eq!(trailed_trigger, Some(Price::from("1495.00")));
        assert_eq!(trailed_price, Some(Price::from("1494.50")));
        let commands = risk_commands.get_messages();

        let [TradingCommand::SubmitOrder(released)] = commands.as_slice() else {
            panic!("expected one released SubmitOrder, was {commands:?}");
        };

        assert_eq!(released.client_order_id, client_order_id);
        let cache = cache.borrow();
        let released_order = cache.order(&client_order_id).unwrap();
        assert_eq!(released_order.order_type(), OrderType::Limit);
        assert_eq!(released_order.price(), Some(Price::from("1494.50")));
    }

    #[rstest]
    fn test_trailing_stop_limit_without_limit_price_triggered_after_submit(
        instrument: CryptoPerpetual,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        let (handler, risk_commands): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        add_instrument_to_cache(&cache, &instrument);

        let mut core = OrderMatchingCore::new(instrument.id(), instrument.price_increment());
        core.set_bid_raw(Price::from("5000.00"));
        core.set_ask_raw(Price::from("5001.00"));
        emulator
            .borrow_mut()
            .matching_cores
            .insert(instrument.id(), core);

        let order = OrderTestBuilder::new(OrderType::TrailingStopLimit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-TRAILING-LIMIT-1"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .trigger_price(Price::from("5045.00"))
            .trigger_type(TriggerType::LastOrBidAsk)
            .activation_price(Price::from("5050.00"))
            .trailing_offset(dec!(10))
            .limit_offset(dec!(5))
            .trailing_offset_type(TrailingOffsetType::Price)
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);

        // Quote-only data: activation touches but `LastOrBidAsk` cannot price the limit
        // without a last, so the crossed trigger must hold the order rather than release it.
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "5055.00", "5056.00"));
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "5044.00", "5045.00"));

        let held_price = cache.borrow().order(&client_order_id).unwrap().price();
        let held_commands = risk_commands.get_messages().len();

        // The first trade prices the limit, and the next update releases it
        emulator
            .borrow_mut()
            .on_trade_tick(create_trade_tick(&instrument, "5044.00"));
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "5044.00", "5045.00"));

        assert_eq!(held_price, None);
        assert_eq!(held_commands, 0);
        let commands = risk_commands.get_messages();

        let [TradingCommand::SubmitOrder(released)] = commands.as_slice() else {
            panic!("expected one released SubmitOrder, was {commands:?}");
        };

        assert_eq!(released.client_order_id, client_order_id);
        let cache = cache.borrow();
        let released_order = cache.order(&client_order_id).unwrap();
        assert_eq!(released_order.order_type(), OrderType::Limit);
        assert_eq!(released_order.price(), Some(Price::from("5039.00")));
    }

    #[rstest]
    fn test_trailing_stop_limit_without_limit_price_triggered_by_modify(
        instrument: CryptoPerpetual,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        let (handler, risk_commands): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        add_instrument_to_cache(&cache, &instrument);

        let mut core = OrderMatchingCore::new(instrument.id(), instrument.price_increment());
        core.set_bid_raw(Price::from("5000.00"));
        core.set_ask_raw(Price::from("5001.00"));
        emulator
            .borrow_mut()
            .matching_cores
            .insert(instrument.id(), core);

        let order = OrderTestBuilder::new(OrderType::TrailingStopLimit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-TRAILING-LIMIT-2"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .trigger_type(TriggerType::LastOrBidAsk)
            .activation_price(Price::from("5050.00"))
            .trailing_offset(dec!(10))
            .limit_offset(dec!(5))
            .trailing_offset_type(TrailingOffsetType::Price)
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);
        let _exec_events =
            register_exec_event_handler(cache.clone(), "ExecEngine.process.trailing_modify");
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "5055.00", "5056.00"));

        let modify = ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            instrument.id(),
            client_order_id,
            None,
            None,
            None,
            Some(Price::from("5060.00")),
            UUID4::new(),
            0.into(),
            None,
            None,
            None,
        );
        emulator.borrow_mut().handle_modify_order(&modify);

        let held_commands = risk_commands.get_messages().len();
        let held_in_core =
            emulator.borrow().matching_cores[&instrument.id()].order_exists(client_order_id);

        let (held_status, held_trigger, held_price) = {
            let cache = cache.borrow();
            let held_order = cache.order(&client_order_id).unwrap();
            (
                held_order.status(),
                held_order.trigger_price(),
                held_order.price(),
            )
        };

        // The first trade prices the limit, and the next update releases it
        emulator
            .borrow_mut()
            .on_trade_tick(create_trade_tick(&instrument, "5055.00"));
        emulator
            .borrow_mut()
            .on_quote_tick(create_quote_tick(&instrument, "5055.00", "5056.00"));

        assert_eq!(held_commands, 0);
        assert!(held_in_core);
        assert_eq!(held_status, OrderStatus::Emulated);
        assert_eq!(held_trigger, Some(Price::from("5060.00")));
        assert_eq!(held_price, None);
        let commands = risk_commands.get_messages();

        let [TradingCommand::SubmitOrder(released)] = commands.as_slice() else {
            panic!("expected one released SubmitOrder, was {commands:?}");
        };

        assert_eq!(released.client_order_id, client_order_id);
        let cache = cache.borrow();
        let released_order = cache.order(&client_order_id).unwrap();
        assert_eq!(released_order.order_type(), OrderType::Limit);
        assert_eq!(released_order.price(), Some(Price::from("5050.00")));
    }

    #[rstest]
    fn test_released_order_preserves_chronological_event_history(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        add_instrument_to_cache(&cache, &instrument);
        let mut core = OrderMatchingCore::new(instrument.id(), instrument.price_increment());
        core.set_bid_raw(Price::from("5099.00"));
        core.set_ask_raw(Price::from("5101.00"));
        emulator
            .borrow_mut()
            .matching_cores
            .insert(instrument.id(), core);

        let order = create_stop_limit_order(&instrument, TriggerType::BidAsk);
        let client_order_id = order.client_order_id();
        let original_init = OrderEventAny::Initialized(order.init_event().clone());
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);

        let cache = cache.borrow();
        let transformed = cache.order(&client_order_id).unwrap();
        let events = transformed.events();

        assert_eq!(
            events.first(),
            Some(&&original_init),
            "released order history must start with the original OrderInitialized event, was {events:?}",
        );
    }

    #[rstest]
    #[case::fill(false, false)]
    #[case::snapshot(true, false)]
    #[case::order_only(true, true)]
    fn test_on_start_cancels_oto_child_after_netting_position_reopens(
        instrument: CryptoPerpetual,
        #[case] reconciled: bool,
        #[case] order_only: bool,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        let instrument = InstrumentAny::CryptoPerpetual(instrument);
        let position_id = PositionId::from("P-OTO");
        let covering_fill_id = UUID4::new();
        let parent_fill = if order_only {
            ParentFill::OrderOnly(covering_fill_id)
        } else if reconciled {
            ParentFill::Reconciled(Some(covering_fill_id))
        } else {
            ParentFill::Applied
        };

        let (parent_id, child_id) =
            cache_emulated_oto_pair(&mut cache.borrow_mut(), &instrument, position_id, |fill| {
                parent_fill.apply(fill);
            });

        let opening_fill = cache
            .borrow()
            .order_ref(&parent_id)
            .unwrap()
            .last_event()
            .clone();
        let mut opening_fill: OrderFilled = opening_fill.into();
        if reconciled {
            opening_fill.position_id = Some(position_id);
            opening_fill.client_order_id = ClientOrderId::from("O-ORIGINAL-SNAPSHOT");
            opening_fill.trade_id = TradeId::from("T-ORIGINAL-SNAPSHOT");
            opening_fill.event_id = covering_fill_id;
        }

        let mut position = Position::new(&instrument, opening_fill);

        let closing_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-CLOSE"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .build();
        let closing_fill = OrderFilledTestBuilder::new(&closing_order, &instrument)
            .trade_id(TradeId::from("T-CLOSE"))
            .position_id(position_id)
            .last_px(Price::from("5001.00"))
            .ts_event(2.into())
            .build();
        position.apply(&closing_fill.into());

        let mut builder = OrderTestBuilder::new(OrderType::Market);
        builder
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-REOPEN"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(1))
            .submit(true);

        if reconciled {
            builder.tags(vec![Ustr::from(RECONCILIATION_ORDER_TAG)]);
        }

        let mut reopening_order = builder.build();

        let OrderEventAny::Filled(mut reopening_fill) =
            OrderFilledTestBuilder::new(&reopening_order, &instrument)
                .trade_id(TradeId::from("T-REOPEN"))
                .position_id(position_id)
                .last_px(Price::from("5002.00"))
                .ts_event(3.into())
                .build()
        else {
            unreachable!()
        };

        reopening_fill.reconciliation = reconciled;
        reopening_fill.venue_order_id = VenueOrderId::from("V-REOPEN");
        let reopened_position = Position::new(&instrument, reopening_fill.clone());
        reopening_order
            .apply(OrderEventAny::Filled(reopening_fill))
            .unwrap();

        {
            let mut cache = cache.borrow_mut();
            cache.add_position(&position, OmsType::Netting).unwrap();
            cache.purge_position(position_id, false).unwrap();
            assert!(!cache.position_exists(&position_id));

            let reopening_order_id = reopening_order.client_order_id();
            cache
                .add_order(reopening_order, Some(position_id), None, false)
                .unwrap();
            cache
                .add_position(&reopened_position, OmsType::Netting)
                .unwrap();
            cache.build_index();

            let reopened = cache.position_ref(&position_id).unwrap();
            assert!(reopened.is_open());
            assert_eq!(reopened.opening_order_id, reopening_order_id);
            assert_eq!(
                cache.position_id(&parent_id).copied(),
                (!order_only).then_some(position_id)
            );
        }

        emulator.borrow_mut().on_start().unwrap();

        assert_emulated_oto_recovery(
            &cache,
            &emulator,
            instrument.id(),
            child_id,
            OrderStatus::Canceled,
        );
    }

    #[rstest]
    #[case::cached(false, true, false)]
    #[case::purged(true, true, false)]
    #[case::legacy_purged(true, false, false)]
    #[case::order_only(true, true, true)]
    fn test_on_start_reactivates_oto_child_of_snapshot_reconciled_position(
        instrument: CryptoPerpetual,
        #[case] purge_snapshot: bool,
        #[case] record_coverage: bool,
        #[case] order_only: bool,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        let instrument = InstrumentAny::CryptoPerpetual(instrument);
        let position_id = PositionId::from("P-OTO");
        let snapshot_order_id = ClientOrderId::from("O-SNAPSHOT");

        let child_id = {
            let mut cache = cache.borrow_mut();
            let covering_fill_id = UUID4::new();
            let parent_fill = if order_only {
                ParentFill::OrderOnly(covering_fill_id)
            } else {
                ParentFill::Reconciled(record_coverage.then_some(covering_fill_id))
            };

            let (parent_id, child_id) =
                cache_emulated_oto_pair(&mut cache, &instrument, position_id, |fill| {
                    parent_fill.apply(fill);
                });

            let account_id = cache.order_ref(&parent_id).unwrap().account_id().unwrap();
            let mut snapshot_order = OrderTestBuilder::new(OrderType::Market)
                .instrument_id(instrument.id())
                .client_order_id(snapshot_order_id)
                .side(OrderSide::Buy)
                .quantity(Quantity::from(1))
                .tags(vec![Ustr::from(RECONCILIATION_ORDER_TAG)])
                .submit(true)
                .build();

            let OrderEventAny::Filled(mut snapshot_fill) =
                OrderFilledTestBuilder::new(&snapshot_order, &instrument)
                    .trade_id(TradeId::from("T-SNAPSHOT"))
                    .position_id(position_id)
                    .account_id(account_id)
                    .last_px(Price::from("5000.00"))
                    .ts_event(2.into())
                    .build()
            else {
                unreachable!()
            };

            snapshot_fill.reconciliation = true;
            snapshot_fill.event_id = covering_fill_id;
            snapshot_fill.venue_order_id = VenueOrderId::from("V-SNAPSHOT");
            let position = Position::new(&instrument, snapshot_fill.clone());
            snapshot_order
                .apply(OrderEventAny::Filled(snapshot_fill))
                .unwrap();
            cache
                .add_order(snapshot_order, Some(position_id), None, false)
                .unwrap();
            cache.add_position(&position, OmsType::Netting).unwrap();
            if purge_snapshot {
                cache.purge_order(snapshot_order_id, false).unwrap();
            }

            assert_eq!(cache.order_exists(&snapshot_order_id), !purge_snapshot);
            assert_eq!(
                cache.position_id(&parent_id).copied(),
                (!order_only).then_some(position_id)
            );
            assert_eq!(
                cache.position_ref(&position_id).unwrap().client_order_ids(),
                vec![snapshot_order_id],
            );
            child_id
        };

        emulator.borrow_mut().on_start().unwrap();

        assert_emulated_oto_recovery(
            &cache,
            &emulator,
            instrument.id(),
            child_id,
            OrderStatus::Emulated,
        );
    }

    #[rstest]
    fn test_on_order_book_deltas_updates_core_and_releases_emulated_order(
        instrument: CryptoPerpetual,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        let risk_commands = register_risk_command_handler("RiskEngine.queue_execute.book_deltas");
        add_instrument_to_cache(&cache, &instrument);

        let deltas = OrderBookDeltas::new(
            instrument.id(),
            vec![OrderBookDelta::clear(
                instrument.id(),
                0,
                0.into(),
                0.into(),
            )],
        );

        // Missing matching core must return without panicking
        emulator.borrow_mut().on_order_book_deltas(&deltas);

        let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
        let client_order_id = order.client_order_id();
        submit_to_emulator(&cache, &emulator, &instrument, &order);

        let mut book = OrderBook::new(instrument.id(), BookType::L1_MBP);
        let quote = create_quote_tick(&instrument, "5099.00", "5101.00");
        book.update_quote_tick(&quote).unwrap();
        cache.borrow_mut().add_order_book(book).unwrap();

        emulator.borrow_mut().on_order_book_deltas(&deltas);

        let emulator_ref = emulator.borrow();
        let core = emulator_ref.get_matching_core(&instrument.id()).unwrap();
        assert_eq!(core.bid, Some(Price::from("5099.00")));
        assert_eq!(core.ask, Some(Price::from("5101.00")));
        assert!(!core.order_exists(client_order_id));
        assert_eq!(
            cache.borrow().order(&client_order_id).unwrap().status(),
            OrderStatus::Released
        );
        assert!(matches!(
            risk_commands.get_messages().as_slice(),
            [TradingCommand::SubmitOrder(cmd)] if cmd.client_order_id == client_order_id
        ));
    }

    #[rstest]
    fn test_submit_activated_trailing_stop_without_trigger_or_market_data_cancels(
        instrument: CryptoPerpetual,
    ) {
        let (_clock, cache, emulator) = create_emulator();
        add_instrument_to_cache(&cache, &instrument);
        let mut order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-TRAILING-NO-DATA"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        OrderEmulator::set_trailing_stop_activated(&mut order, Price::from("5050.00"));
        let client_order_id = order.client_order_id();
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator.borrow_mut().handle_submit_order(&command);

        let emulator_ref = emulator.borrow();
        let core = emulator_ref.get_matching_core(&instrument.id()).unwrap();
        assert_eq!(
            cache.borrow().order(&client_order_id).unwrap().status(),
            OrderStatus::Canceled
        );
        assert!(!core.order_exists(client_order_id));
        assert!(
            !emulator_ref
                .get_submit_order_commands()
                .contains_key(&client_order_id)
        );
        assert!(emulator_ref.subscribed_quotes().is_empty());
        assert_eq!(emulator_ref.subscribed_strategy_count(), 0);
    }

    #[cfg(debug_assertions)]
    #[rstest]
    #[should_panic(expected = "duplicate add_order for")]
    fn test_duplicate_submit_order_panics_on_duplicate_core_entry(instrument: CryptoPerpetual) {
        let (_clock, cache, emulator) = create_emulator();
        add_instrument_to_cache(&cache, &instrument);
        let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
        let command = create_submit_order(&instrument, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        emulator.borrow_mut().handle_submit_order(&command);
        emulator.borrow_mut().handle_submit_order(&command);
    }
}
