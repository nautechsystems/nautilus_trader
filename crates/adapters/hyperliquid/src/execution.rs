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

//! Live execution client implementation for the Hyperliquid adapter.

use std::{
    cell::RefCell, collections::VecDeque, future::Future, rc::Rc, sync::Arc, time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use nautilus_common::{
    cache::{Cache, fifo::FifoCache},
    clients::{ExecutionClient, ExecutionReportTask},
    live::runner::get_exec_event_sender,
    messages::{
        ExecutionReport as EngineExecutionReport,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
            GenerateOrderStatusReport, GenerateOrderStatusReports, GeneratePositionStatusReports,
            ModifyOrder, QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
        },
    },
    msgbus::{InstrumentSubscription, TypedHandler, switchboard::get_instruments_pattern},
};
use nautilus_core::{
    DurationNanos, Params, UUID4, UnixNanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    ExecutionClientCore, ExecutionEventEmitter, SocketControl,
    execution::{
        context::OrderContext, failure::CommandFailure, reports::retain_order_status_reports,
    },
    task::{TaskGroup, TaskGroupGuard, TaskSpawner},
};
use nautilus_model::{
    accounts::AccountAny,
    enums::{AccountType, OmsType, OrderSide, OrderStatus, OrderType},
    events::{OrderDeniedReason, OrderEventAny},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, OrderListId, StrategyId, Venue,
        VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderList, any::OrderAny},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, MarginBalance, Price, Quantity},
};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use crate::{
    account::resolve_execution_account_address,
    common::{
        consts::{
            HYPERLIQUID_BUILDER_APPROVAL_DOCS_URL, HYPERLIQUID_BUILDER_FEE_NOT_APPROVED,
            HYPERLIQUID_POST_ONLY_WOULD_MATCH, HYPERLIQUID_SUPPORTED_ORDER_TYPES,
            HYPERLIQUID_VENUE,
        },
        credential::Secrets,
        enums::{HyperliquidAccountAbstraction, HyperliquidFillDirection, HyperliquidProductType},
        parse::{
            account_state_info, derive_market_order_price, derive_trigger_limit_price,
            extract_error_message, extract_inner_error, extract_inner_errors,
            normalize_or_validate_wire_price, order_to_hyperliquid_request_with_optional_decimals,
            parse_combined_account_balances_and_margins, validate_derived_price,
            validate_market_order_time_in_force, validate_order_instructions,
        },
    },
    config::HyperliquidExecutionClientConfig,
    http::{
        client::{HYPERLIQUID_RECENT_HISTORY_LIMIT, HyperliquidHttpClient, OrderStatusLookup},
        models::{
            ClearinghouseState, Cloid, HyperliquidExchangeAction,
            HyperliquidExchangeCancelByCloidRequest, HyperliquidExchangeCancelOrderRequest,
            HyperliquidExchangeGrouping, HyperliquidExchangeModifyOrderRequest,
            HyperliquidExchangeModifyTarget, HyperliquidExchangeOrderKind,
            HyperliquidExchangePlaceOrderRequest, HyperliquidExchangeTpSl, HyperliquidFill,
            HyperliquidFills, HyperliquidOrderStatusEntry, SpotClearinghouseState,
        },
        parse::{FillCommissionError, derive_outcome_settlements},
    },
    outcome_settlement::{OutcomeSettlementTracker, build_settlement_fills},
    websocket::{
        ExecutionReport, NautilusWsMessage, USER_STREAMS_ENDPOINT,
        client::{HyperliquidWebSocketClient, PostRequestError},
        dispatch::{
            CorrectiveReduce, DispatchOutcome, WsDispatchState, dispatch_order_event,
            dispatch_order_fill, promote_replacement_from_query, venue_oid,
        },
        parse::clear_invalid_trigger_price,
    },
};

const TASK_SHUTDOWN_DENIAL_REASON: &str = "Hyperliquid execution client is shutting down";
const RECONNECT_SUBSCRIPTION_TIMEOUT: Duration = Duration::from_secs(10);

// Covers timestamp disorder between `orderUpdates` and `userEvents` and clock skew in the
// stream start time; recovered reports the stream already processed are deduplicated.
const RECONNECT_RECOVERY_MARGIN: DurationNanos = DurationNanos::from_secs(30);

// The history endpoints can lag the live state by seconds, so recovery reads them again after this
const RECONNECT_FOLLOW_UP_DELAY: Duration = Duration::from_secs(5);
const CANCEL_FILL_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
const INSTRUMENT_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct HyperliquidExecutionClient {
    core: ExecutionClientCore,
    clock: &'static AtomicTime,
    config: HyperliquidExecutionClientConfig,
    emitter: ExecutionEventEmitter,
    http_client: HyperliquidHttpClient,
    ws_client: HyperliquidWebSocketClient,
    instrument_subscription: Option<InstrumentSubscription>,
    instruments_pending: Rc<RefCell<Option<Vec<InstrumentAny>>>>,
    session_tasks: TaskGroup,
    pending_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
    ws_dispatch_state: Arc<WsDispatchState>,
    staged_brackets: Arc<Mutex<StagedBracketState>>,
    outcome_settlement_tracker: Arc<Mutex<OutcomeSettlementTracker>>,
}

impl HyperliquidExecutionClient {
    /// Arms, replaces, or clears the account-wide scheduled cancellation of all open orders.
    ///
    /// See [`HyperliquidHttpClient::schedule_cancel`] for timestamp and lifecycle requirements.
    ///
    /// # Errors
    ///
    /// Returns an error if [`HyperliquidHttpClient::schedule_cancel`] fails.
    pub async fn schedule_cancel(&self, time: Option<u64>) -> anyhow::Result<()> {
        self.http_client.schedule_cancel(time).await?;
        Ok(())
    }

    /// Returns a reference to the configuration.
    pub fn config(&self) -> &HyperliquidExecutionClientConfig {
        &self.config
    }

    /// Returns a reference to the shared WebSocket dispatch state.
    ///
    /// Exposes the context map, pending-modify markers, and cached venue
    /// order ids used by the two-tier dispatch contract. The state is
    /// read-write via an [`Arc`]; callers must not mutate it directly, but
    /// it is useful for inspection in tests and for live debugging.
    #[must_use]
    pub fn ws_dispatch_state(&self) -> &Arc<WsDispatchState> {
        &self.ws_dispatch_state
    }

    /// Returns `true` when every background task spawned via `spawn_task`
    /// has completed.
    ///
    /// Used in tests to wait for submit / modify / cancel action round-trips
    /// that fire on the runtime to finish before asserting on dispatch
    /// state, avoiding bare `sleep` calls when a negative condition needs
    /// to be checked after the spawned work is done.
    #[must_use]
    pub fn pending_tasks_all_finished(&self) -> bool {
        self.pending_tasks.all_finished()
    }

    fn resolve_slippage_bps(&self, params: Option<&Params>) -> Result<u32, OrderDeniedReason> {
        let Some(value) = params.and_then(|p| p.get("market_order_slippage_bps")) else {
            return Ok(self.config.market_order_slippage_bps);
        };

        let value = value
            .as_u64()
            .ok_or_else(|| OrderDeniedReason::ValidationFailed {
                detail: "market_order_slippage_bps must be an unsigned integer".to_string(),
            })?;

        u32::try_from(value).map_err(|_| OrderDeniedReason::ValidationFailed {
            detail: "market_order_slippage_bps exceeds u32 range".to_string(),
        })
    }

    fn validate_order(&self, order: &OrderAny) -> anyhow::Result<()> {
        validate_order_for_hyperliquid(order)?;
        anyhow::ensure!(
            self.http_client.allows_instrument(order.instrument_id()),
            "Order outside execution product scope"
        );
        Ok(())
    }

    fn validate_order_submission(&self, order: &OrderAny) -> anyhow::Result<()> {
        self.validate_order(order)?;
        validate_order_instructions(order)?;
        Ok(())
    }

    fn resolve_limit_price(
        &self,
        order: &OrderAny,
        converted_price: Decimal,
        price_decimals: Option<u8>,
        slippage_bps: u32,
    ) -> Result<Decimal, OrderDeniedReason> {
        let order_type = order.order_type();
        let mut price = converted_price;

        if order_type == OrderType::Market {
            let instrument_id = order.instrument_id();
            let cache = self.core.cache();

            let quote =
                cache
                    .quote(&instrument_id)
                    .ok_or(OrderDeniedReason::MarketPriceUnavailable {
                        order_type,
                        instrument_id,
                    })?;

            let is_buy = order.order_side() == OrderSide::Buy;
            price =
                derive_market_order_price(quote, is_buy, price_decimals.unwrap_or(2), slippage_bps);
        }

        validate_derived_price(order_type, price)?;
        Ok(price)
    }

    fn order_request(
        &self,
        order: &OrderAny,
        slippage_bps: u32,
    ) -> anyhow::Result<(HyperliquidExchangePlaceOrderRequest, Option<u8>)> {
        let symbol = order.instrument_id().symbol.inner();
        let asset = self
            .http_client
            .get_asset_index_for_symbol(symbol)
            .with_context(|| format!("Asset index not found for {symbol}"))?;
        let price_decimals = self.http_client.get_price_precision_for_symbol(symbol);
        let cloid = self
            .http_client
            .cached_client_order_id_cloid(&order.client_order_id())
            .unwrap_or_else(|| Cloid::from_client_order_id(order.client_order_id()));
        let mut request = order_to_hyperliquid_request_with_optional_decimals(
            order,
            asset,
            price_decimals,
            self.config.normalize_prices,
            slippage_bps,
            None,
        )?;
        request.cloid = Some(cloid);

        if let Some(base_size) = self
            .quote_converted_size(order)
            .map_err(|reason| anyhow::anyhow!("{reason}"))?
        {
            request.size = base_size;
        }

        // Market orders need a limit price derived from the cached quote,
        // leaving the conversion's zero placeholder when none is cached.
        if order.order_type() == OrderType::Market {
            let instrument_id = order.instrument_id();
            let cache = self.core.cache();

            if let Some(quote) = cache.quote(&instrument_id) {
                let is_buy = order.order_side() == OrderSide::Buy;
                request.price = derive_market_order_price(
                    quote,
                    is_buy,
                    price_decimals.unwrap_or(2),
                    slippage_bps,
                );
            }
        }

        Ok((request, price_decimals))
    }

    fn list_order_request(
        &self,
        order: &OrderAny,
        slippage_bps: Result<u32, OrderDeniedReason>,
    ) -> anyhow::Result<HyperliquidExchangePlaceOrderRequest> {
        self.validate_order_submission(order)?;
        let (request, _) = self.order_request(order, slippage_bps?)?;
        let order_type = order.order_type();
        let instrument_id = order.instrument_id();

        // The request keeps a zero price for a MARKET order without a cached quote
        if order_type == OrderType::Market && self.core.cache().quote(&instrument_id).is_none() {
            return Err(OrderDeniedReason::MarketPriceUnavailable {
                order_type,
                instrument_id,
            }
            .into());
        }

        validate_derived_price(order_type, request.price)?;
        Ok(request)
    }

    // Hyperliquid accepts only base-denominated sizes on the wire, so a quote
    // amount must convert (or deny) before it can reach the venue.
    fn quote_converted_size(&self, order: &OrderAny) -> Result<Option<Decimal>, OrderDeniedReason> {
        if !order.is_quote_quantity() {
            return Ok(None);
        }

        let instrument_id = order.instrument_id();
        let cache = self.core.cache();

        let Some(instrument) = cache.instrument(&instrument_id) else {
            return Err(OrderDeniedReason::InstrumentNotFound { instrument_id });
        };

        let Some(quote) = cache.quote(&instrument_id) else {
            return Err(OrderDeniedReason::MarketPriceUnavailable {
                order_type: order.order_type(),
                instrument_id,
            });
        };

        let reference_price = if order.order_side() == OrderSide::Buy {
            quote.ask_price
        } else {
            quote.bid_price
        };

        let base_size = instrument
            .try_calculate_base_quantity(order.quantity(), reference_price)
            .map_err(|e| OrderDeniedReason::ValidationFailed {
                detail: format!("Quote-denominated quantity conversion failed: {e}"),
            })?;

        if base_size.is_zero() {
            return Err(OrderDeniedReason::ValidationFailed {
                detail: format!(
                    "Quote-denominated quantity {} converts to a zero base size at the instrument size precision",
                    order.quantity()
                ),
            });
        }

        Ok(Some(base_size.as_decimal().normalize()))
    }

    async fn restore_staged_brackets(&self) -> anyhow::Result<Vec<ClientOrderId>> {
        let order_lists = self
            .core
            .cache()
            .order_lists(Some(&self.core.venue), None, None, None)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        let mut brackets = Vec::new();
        let mut ready_parent_ids = Vec::new();

        for order_list in order_lists {
            let Some(orders) = self.cached_bracket_orders(&order_list) else {
                continue;
            };

            brackets.extend(self.request_restored_bracket(order_list.id, orders).await?);
        }

        // A failed venue lookup returns above, so a later connect restores every bracket again
        for bracket in brackets {
            ready_parent_ids.extend(self.apply_restored_bracket(bracket));
        }

        if !ready_parent_ids.is_empty() {
            log::info!(
                "Restored {} staged bracket parent(s) with prior fills",
                ready_parent_ids.len(),
            );
        }

        Ok(ready_parent_ids)
    }

    fn cached_bracket_orders(&self, order_list: &OrderList) -> Option<Vec<OrderAny>> {
        let cache = self.core.cache();
        let orders = order_list
            .client_order_ids
            .iter()
            .map(|client_order_id| cache.order(client_order_id).map(|order| order.clone()))
            .collect::<Option<Vec<_>>>()?;

        // A list rebuilt after a purge can lack a closed member that its orders still link to
        let is_complete = orders
            .iter()
            .filter_map(|order| order.linked_order_ids())
            .flatten()
            .all(|linked_id| order_list.client_order_ids.contains(linked_id));

        (is_complete
            && determine_order_list_grouping(&orders) == HyperliquidExchangeGrouping::NormalTpsl)
            .then_some(orders)
    }

    async fn request_restored_bracket(
        &self,
        order_list_id: OrderListId,
        mut orders: Vec<OrderAny>,
    ) -> anyhow::Result<Option<RestoredBracket>> {
        let parent_id = orders[0].client_order_id();

        // The emulator or the execution algorithm submits the children of a list routed to it
        if orders[0].exec_algorithm_id().is_some()
            || orders
                .iter()
                .any(|order| order.init_event().emulation_trigger.is_some())
        {
            return Ok(None);
        }

        let children = orders[1..].to_vec();
        let order_count = orders.len();
        orders.retain(|order| Self::can_restore_bracket_order(order, parent_id));
        let skipped_children = orders.len() < order_count;

        let mut price_decimals = AHashMap::new();

        let (mut orders, mut requests) = match orders
            .iter()
            .map(|order| {
                self.validate_order(order)?;
                let (request, decimals) =
                    self.order_request(order, self.config.market_order_slippage_bps)?;
                price_decimals.insert(order.client_order_id(), decimals);
                Ok(request)
            })
            .collect::<anyhow::Result<Vec<_>>>()
        {
            Ok(requests) => order_normal_tpsl_submission(
                orders,
                requests,
                HyperliquidExchangeGrouping::NormalTpsl,
            ),
            Err(e) => {
                log::warn!("Cannot restore staged bracket {order_list_id}: {e}");
                return Ok(None);
            }
        };

        let parent = orders.remove(0);
        let parent_request = requests.remove(0);
        let (held_children, mut active_children): (Vec<_>, Vec<_>) = orders
            .drain(..)
            .zip(requests.drain(..))
            .filter(|(order, _)| order.is_active_local())
            .map(|(order, request)| StagedBracketChild {
                order,
                request,
                slippage_bps: self.config.market_order_slippage_bps,
            })
            .partition(|child| child.order.status() == OrderStatus::Initialized);

        if !self.can_restore_bracket_parent(
            &parent,
            &held_children,
            &active_children,
            skipped_children,
        ) {
            return Ok(None);
        }

        let mut exit_closed = self.request_exit_closed(&children).await?;
        let mut staged_children = Vec::new();
        let mut venue_order_ids = Vec::new();

        for child in held_children {
            match self.request_bracket_order_report(&child.order).await? {
                Some(report) => {
                    log::warn!(
                        "Skipping submission of bracket child {}: already at the venue with \
                         oid {} and status {}",
                        child.order.client_order_id(),
                        report.venue_order_id,
                        report.order_status
                    );

                    exit_closed |= report.order_status.is_closed();
                    venue_order_ids.push((child.order.client_order_id(), report.venue_order_id));
                    active_children.push(child);
                }
                None => staged_children.push(child),
            }
        }

        let action = if exit_closed {
            HeldChildrenAction::Cancel
        } else if staged_children.is_empty() {
            HeldChildrenAction::Hold
        } else {
            self.request_held_children_action(&parent).await?
        };

        if action != HeldChildrenAction::Cancel {
            for child in &mut staged_children {
                let decimals = price_decimals[&child.order.client_order_id()];
                self.restore_held_price(&parent_id, child, decimals);
            }
        }

        Ok(Some(RestoredBracket {
            parent,
            parent_request,
            action,
            staged_children,
            active_children,
            venue_order_ids,
        }))
    }

    fn restore_held_price(
        &self,
        parent_id: &ClientOrderId,
        child: &mut StagedBracketChild,
        price_decimals: Option<u8>,
    ) {
        let order = &child.order;
        if order.price().is_some()
            || !matches!(
                order.order_type(),
                OrderType::StopMarket | OrderType::MarketIfTouched
            )
        {
            return;
        }

        let slippage_bps = self
            .staged_brackets
            .lock()
            .held_slippage_bps(parent_id, order);

        let Some(slippage_bps) = slippage_bps else {
            log::warn!(
                "Restoring bracket child {} with configured slippage of {} bps, \
                 no matching staged price",
                order.client_order_id(),
                child.slippage_bps,
            );
            return;
        };

        if slippage_bps != child.slippage_bps {
            let trigger = order.trigger_price().expect("validated trigger order");
            child.request.price = derive_trigger_limit_price(
                trigger.as_decimal(),
                child.request.is_buy,
                price_decimals.unwrap_or(2),
                slippage_bps,
            );
            child.slippage_bps = slippage_bps;
        }
    }

    fn apply_restored_bracket(&self, bracket: RestoredBracket) -> Option<ClientOrderId> {
        let RestoredBracket {
            parent,
            parent_request,
            action,
            mut staged_children,
            active_children,
            venue_order_ids,
        } = bracket;
        let parent_id = parent.client_order_id();
        self.restore_order_context(&parent, &parent_request);

        for child in &active_children {
            self.restore_order_context(&child.order, &child.request);

            if child.order.status() == OrderStatus::Initialized {
                self.emitter.emit_order_submitted(&child.order, None);
            }
        }

        for (client_order_id, venue_order_id) in venue_order_ids {
            self.ws_dispatch_state
                .record_venue_order_id(client_order_id, venue_order_id);
        }

        if action == HeldChildrenAction::Cancel {
            for child in staged_children.drain(..) {
                self.emitter.emit_order_canceled(
                    &child.order,
                    None,
                    self.clock.get_time_ns(),
                    None,
                );
            }
        }

        let has_staged_children = !staged_children.is_empty();
        let mut state = self.staged_brackets.lock();
        // An earlier connect can stage a bracket and then fail before sending its children
        state.cancel_for_parent(&parent_id);

        if has_staged_children {
            state.stage(parent_id, staged_children);
        }

        state.restore_active(&active_children);
        drop(state);

        (has_staged_children && action == HeldChildrenAction::Submit).then_some(parent_id)
    }

    // Startup reconciliation applies an offline fill to the cache without releasing held children
    async fn request_held_children_action(
        &self,
        parent: &OrderAny,
    ) -> anyhow::Result<HeldChildrenAction> {
        if parent.is_closed() && self.is_bracket_position_closed(&parent.client_order_id()) {
            return Ok(HeldChildrenAction::Cancel);
        }

        if parent.filled_qty().non_zero() {
            return Ok(HeldChildrenAction::Submit);
        }

        let action = match self.request_bracket_order_report(parent).await? {
            Some(report) if report.filled_qty.non_zero() => HeldChildrenAction::Submit,
            Some(report) if report.order_status.is_closed() => HeldChildrenAction::Cancel,
            None if parent.is_closed() => HeldChildrenAction::Cancel,
            _ => HeldChildrenAction::Hold,
        };

        Ok(action)
    }

    async fn request_exit_closed(&self, children: &[OrderAny]) -> anyhow::Result<bool> {
        // A held child canceled locally has no venue order ID and leaves its sibling in place
        if children
            .iter()
            .any(|child| child.is_closed() && child.venue_order_id().is_some())
        {
            return Ok(true);
        }

        let is_held = |child: &&OrderAny| child.status() == OrderStatus::Initialized;

        if !children.iter().any(|child| is_held(&child)) {
            return Ok(false);
        }

        for child in children
            .iter()
            .filter(|child| !child.is_closed() && !is_held(child))
        {
            let report = self.request_bracket_order_report(child).await?;
            if report.is_some_and(|report| report.order_status.is_closed()) {
                return Ok(true);
            }
        }

        Ok(false)
    }

    // A netting position reuses its ID, so a later cycle does not hold the entry's fills
    fn is_bracket_position_closed(&self, parent_id: &ClientOrderId) -> bool {
        self.core
            .cache()
            .position_for_order(parent_id)
            .is_some_and(|position| {
                position.is_closed() || !position.client_order_ids().contains(parent_id)
            })
    }

    // The cache can lag the venue when the process stops before it persists an update
    async fn request_bracket_order_report(
        &self,
        order: &OrderAny,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let account_address = self.get_account_address()?;
        let client_order_id = order.client_order_id();

        let lookup = self
            .http_client
            .request_order_status_report_by_cloid(&account_address, &client_order_id)
            .await
            .with_context(|| {
                format!("failed to check bracket order {client_order_id} at the venue")
            })?;

        Ok(lookup.map(|lookup| lookup.report))
    }

    fn can_restore_bracket_parent(
        &self,
        parent: &OrderAny,
        staged_children: &[StagedBracketChild],
        active_children: &[StagedBracketChild],
        skipped_children: bool,
    ) -> bool {
        // Another client can own a bracket in the shared cache
        if parent.account_id() != Some(self.core.account_id) || !self.is_own_order(parent) {
            return false;
        }

        let parent_id = parent.client_order_id();

        if staged_children.is_empty()
            && active_children.is_empty()
            && (!skipped_children
                || !parent.is_open()
                || parent.is_quote_quantity()
                || self.ws_dispatch_state.lookup_context(&parent_id).is_some())
        {
            return false;
        }

        parent.is_open()
            || parent.is_inflight()
            || parent.filled_qty().non_zero()
            || (parent.is_closed() && !staged_children.is_empty())
    }

    fn can_restore_bracket_order(order: &OrderAny, parent_id: ClientOrderId) -> bool {
        let client_order_id = order.client_order_id();
        if client_order_id == parent_id || order.status() != OrderStatus::Initialized {
            return true;
        }

        if let Err(reason) =
            validate_market_order_time_in_force(order.order_type(), order.time_in_force())
        {
            // Persisted status can lag a venue send, so leave the order eligible for reconciliation
            log::warn!("Skipping staged Hyperliquid bracket child {client_order_id}: {reason}");
            return false;
        }

        true
    }

    fn restore_order_context(
        &self,
        order: &OrderAny,
        request: &HyperliquidExchangePlaceOrderRequest,
    ) {
        let client_order_id = order.client_order_id();
        let cloid = request.cloid.expect("order conversion must set a CLOID");
        self.http_client
            .cache_client_order_id_cloid(client_order_id, cloid);
        self.ws_client.cache_order_cloid_mapping(
            Ustr::from(&cloid.to_hex()),
            client_order_id,
            Some(request.reduce_only),
        );

        // Venue fills are in base units, so a quote-denominated order stays untracked, and a tracked
        // order can be ahead of the cache
        let is_tracked = self
            .ws_dispatch_state
            .lookup_context(&client_order_id)
            .is_some();

        if !order.is_quote_quantity() && !is_tracked {
            self.ws_dispatch_state.restore_order(order);
        }
    }

    /// Creates a new [`HyperliquidExecutionClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration is invalid or either transport fails to construct.
    pub fn new(
        core: ExecutionClientCore,
        config: HyperliquidExecutionClientConfig,
    ) -> anyhow::Result<Self> {
        config.validate()?;

        let secrets = Secrets::resolve(
            config
                .private_key
                .as_ref()
                .map(|value| value.expose_secret()),
            config.vault_address.as_deref(),
            config.environment,
        )
        .context("Hyperliquid execution client requires private key")?;

        let account_address = resolve_execution_account_address(
            config
                .private_key
                .as_ref()
                .map(|value| value.expose_secret()),
            config.vault_address.as_deref(),
            config.account_address.as_deref(),
            config.environment,
        )?;
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let mut http_client = HyperliquidHttpClient::with_secrets(
            &secrets,
            config.http_timeout_secs,
            proxy_url.clone(),
        )
        .context("failed to create Hyperliquid HTTP client")?;

        http_client.set_product_types(config.product_types.clone())?;
        http_client.set_perp_dexes(config.perp_dexes.as_deref())?;
        http_client.set_account_id(core.account_id);
        http_client.set_account_address(account_address)?;
        http_client.set_normalize_prices(config.normalize_prices);
        http_client.set_market_order_slippage_bps(config.market_order_slippage_bps);
        http_client.set_include_builder_attribution(config.include_builder_attribution);
        http_client.set_info_retry_config(
            config.max_retries,
            Duration::from_millis(config.retry_delay_initial_ms),
            Duration::from_millis(config.retry_delay_max_ms),
        );

        if let Some(url) = &config.base_url_http {
            http_client.set_base_info_url(url.clone());
        }

        if let Some(url) = &config.base_url_exchange {
            http_client.set_base_exchange_url(url.clone());
        }

        let ws_url = config.base_url_ws.clone();
        let mut ws_client = HyperliquidWebSocketClient::new(
            ws_url,
            config.environment,
            Some(core.account_id),
            config.transport_backend,
            proxy_url,
        );
        ws_client = ws_client.with_socket_control(SocketControl::new(
            core.client_id,
            Some(*HYPERLIQUID_VENUE),
            USER_STREAMS_ENDPOINT,
        ));
        ws_client.set_post_timeout(Duration::from_secs(config.ws_post_timeout_secs));

        let clock = get_atomic_clock_realtime();
        let emitter = ExecutionEventEmitter::new(
            clock,
            core.trader_id,
            core.account_id,
            AccountType::Margin,
            None,
        );

        let session_tasks = TaskGroup::new();
        let pending_tasks = TaskGroup::new();

        Ok(Self {
            core,
            clock,
            config,
            emitter,
            http_client,
            ws_client,
            instrument_subscription: None,
            instruments_pending: Rc::new(RefCell::new(Some(Vec::new()))),
            session_tasks,
            pending_tasks,
            shutdown_errors: Vec::new(),
            ws_dispatch_state: Arc::new(WsDispatchState::new()),
            staged_brackets: Arc::new(Mutex::new(StagedBracketState::default())),
            outcome_settlement_tracker: Arc::new(Mutex::new(OutcomeSettlementTracker::new())),
        })
    }

    async fn ensure_instruments_initialized_async(&self) -> anyhow::Result<()> {
        if self.instruments_pending.borrow().is_none() {
            return Ok(());
        }

        let requested_at = self.clock.get_time_ns();
        let instruments = self
            .http_client
            .request_instruments_with_statuses()
            .await
            .context("failed to request Hyperliquid instruments")?
            .instruments;

        if instruments.is_empty() {
            log::warn!(
                "Instrument bootstrap yielded no instruments; WebSocket submissions may fail"
            );
        } else {
            log::debug!("Initialized {} instruments", instruments.len());
        }

        let (mut earlier, later): (Vec<_>, Vec<_>) = self
            .instruments_pending
            .take()
            .unwrap_or_default()
            .into_iter()
            .partition(|instrument| instrument.ts_init() <= requested_at);
        earlier.extend(instruments);
        earlier.extend(later);
        Self::merge_instrument_definitions(&self.http_client, &self.ws_client, earlier);

        Ok(())
    }

    fn start_instrument_refresh(&self) -> anyhow::Result<()> {
        self.session_tasks.spawn(self.instrument_refresh())?;
        Ok(())
    }

    fn instrument_refresh(&self) -> impl Future<Output = ()> + Send + 'static + use<> {
        let http_client = self.http_client.clone();
        let ws_client = self.ws_client.clone();
        let cancellation = self.session_tasks.cancellation_token();
        async move {
            cancellation
                .run_until_cancelled(async {
                    loop {
                        tokio::time::sleep(INSTRUMENT_REFRESH_INTERVAL).await;

                        if let Err(e) = Self::refresh_instruments(&http_client, &ws_client).await {
                            log::warn!(
                                "Failed to refresh Hyperliquid execution instruments: {e:?}"
                            );
                        }
                    }
                })
                .await;
        }
    }

    async fn refresh_instruments(
        http_client: &HyperliquidHttpClient,
        ws_client: &HyperliquidWebSocketClient,
    ) -> anyhow::Result<()> {
        let mut instruments = http_client.fetch_instruments().await?;
        instruments.retain(|instrument| http_client.allows_instrument(instrument.id()));
        Self::merge_instrument_definitions(http_client, ws_client, instruments);
        Ok(())
    }

    async fn refresh_account_state(
        &self,
    ) -> anyhow::Result<(
        ClearinghouseState,
        SpotClearinghouseState,
        HyperliquidAccountAbstraction,
    )> {
        let account_address = self.get_account_address()?;

        let (perp_state, spot_state, abstraction) = self
            .fetch_combined_clearinghouse_state(&account_address)
            .await?;

        log::debug!(
            "Received clearinghouse state: cross_margin_summary={:?}, asset_positions={}, spot_balances={}",
            perp_state.cross_margin_summary,
            perp_state.asset_positions.len(),
            spot_state.balances.len(),
        );

        // Emit for unfunded wallets too, which carry only zero balances, so the account
        // registers for await_account_registered.
        emit_account_state(
            &self.emitter,
            &perp_state,
            &spot_state,
            abstraction,
            self.clock.get_time_ns(),
        )?;

        log::debug!("Account state updated successfully");
        Ok((perp_state, spot_state, abstraction))
    }

    async fn fetch_combined_clearinghouse_state(
        &self,
        account_address: &str,
    ) -> anyhow::Result<(
        ClearinghouseState,
        SpotClearinghouseState,
        HyperliquidAccountAbstraction,
    )> {
        let perp_json = self
            .http_client
            .info_clearinghouse_state(account_address)
            .await
            .context("failed to fetch clearinghouse state")?;
        let perp_state: ClearinghouseState = serde_json::from_value(perp_json)
            .context("failed to deserialize clearinghouse state")?;

        let spot_json = self
            .http_client
            .info_spot_clearinghouse_state(account_address)
            .await
            .context("failed to fetch spot clearinghouse state")?;
        let spot_state: SpotClearinghouseState = serde_json::from_value(spot_json)
            .context("failed to deserialize spot clearinghouse state")?;

        let abstraction = self
            .http_client
            .info_user_abstraction(account_address)
            .await
            .context("failed to fetch user abstraction")?;

        Ok((perp_state, spot_state, abstraction))
    }

    async fn await_account_registered(&self, timeout_secs: f64) -> anyhow::Result<()> {
        let account_id = self.core.account_id;

        if self.core.cache().account(&account_id).is_some() {
            log::info!("Account {account_id} registered");
            return Ok(());
        }

        let start = tokio::time::Instant::now();
        let timeout = Duration::from_secs_f64(timeout_secs);
        let interval = Duration::from_millis(10);

        loop {
            tokio::time::sleep(interval).await;

            if self.core.cache().account(&account_id).is_some() {
                log::info!("Account {account_id} registered");
                return Ok(());
            }

            if start.elapsed() >= timeout {
                anyhow::bail!(
                    "Timeout waiting for account {account_id} to be registered after {timeout_secs}s"
                );
            }
        }
    }

    fn report_client(&self) -> anyhow::Result<HyperliquidReportClient> {
        self.merge_pending_instruments_for_reports();

        Ok(HyperliquidReportClient {
            http_client: self.http_client.clone(),
            account_address: self.get_account_address()?,
        })
    }

    async fn request_mass_status_orders(
        &self,
        account_address: &str,
        dexes: &[Option<Ustr>],
        history_capped: bool,
    ) -> anyhow::Result<(Vec<OrderStatusReport>, Option<Vec<serde_json::Value>>)> {
        let snapshot = if history_capped && self.config.perp_dexes.is_none() && dexes.len() > 1 {
            Some(
                self.ws_client
                    .request_reconciliation_snapshot(account_address, dexes)
                    .await
                    .context("failed to collect capped-history active snapshots")?,
            )
        } else {
            None
        };

        let order_dexes = if snapshot.is_some() {
            &[None][..]
        } else {
            dexes
        };

        let mut order_reports = self
            .http_client
            .request_order_status_reports_for_dexes(account_address, None, order_dexes, true)
            .await
            .context("failed to generate order status reports")?;

        let snapshot_positions = if let Some(snapshot) = snapshot {
            self.http_client
                .add_snapshot_open_order_status_reports(snapshot.orders, &mut order_reports)
                .context("failed to generate snapshot order status reports")?;
            Some(snapshot.positions)
        } else {
            None
        };

        Ok((order_reports, snapshot_positions))
    }

    // Reports carry the CLOID, and an order sent or restored during connect may have no venue order ID
    // in the cache to match on. An unsent order stays unmatched, so its venue order becomes external.
    fn collect_unindexed_orders(&self, orders: &mut UnindexedOrders) {
        let cache = self.core.cache();
        for order in cache.orders_refs(Some(&self.core.venue), None, None, None, None) {
            let client_order_id = order.client_order_id();

            if !self.is_own_order(&order)
                || order.is_closed()
                || cache.venue_order_id(&client_order_id).is_some()
            {
                continue;
            }

            let cloid = self
                .http_client
                .cached_client_order_id_cloid(&client_order_id)
                .or_else(|| {
                    // A child can be sent and filled before its events reach the cache
                    let is_sent = order.status() != OrderStatus::Initialized
                        || self
                            .ws_dispatch_state
                            .filled_orders
                            .contains(&client_order_id);
                    is_sent.then(|| Cloid::from_client_order_id(client_order_id))
                });

            let Some(cloid) = cloid else {
                continue;
            };

            let known = self
                .ws_dispatch_state
                .cached_venue_order_id(&client_order_id);
            let (_, venue_order_id) = orders
                .entry(ClientOrderId::from(cloid.to_hex()))
                .or_insert((client_order_id, None));
            *venue_order_id = venue_order_id.or(known);
        }
    }

    fn has_active_or_cached_order(
        &self,
        fill: &HyperliquidFill,
        instrument_id: InstrumentId,
        active: &[OrderStatusReport],
        unindexed: &UnindexedOrders,
    ) -> bool {
        let venue_order_id = VenueOrderId::new(fill.oid.to_string());

        if active.iter().any(|report| {
            report.venue_order_id == venue_order_id && report.instrument_id == instrument_id
        }) {
            return true;
        }

        let cache = self.core.cache();

        let client_order_id = cache.client_order_id(&venue_order_id).copied().or_else(|| {
            let cloid = ClientOrderId::new_checked(fill.cloid.as_deref()?).ok()?;
            resolve_report_cloid(unindexed, Some(cloid), venue_order_id).filter(|id| {
                cache
                    .venue_order_id(id)
                    .is_none_or(|known| *known == venue_order_id)
            })
        });

        client_order_id
            .and_then(|id| cache.order_ref(&id))
            .is_some_and(|order| {
                order.instrument_id() == instrument_id && self.is_own_order(&order)
            })
    }

    // An order saved without its client is matched on the account
    fn is_own_order(&self, order: &OrderAny) -> bool {
        self.core
            .cache()
            .client_id(&order.client_order_id())
            .map_or_else(
                || {
                    order
                        .account_id()
                        .is_none_or(|account_id| account_id == self.core.account_id)
                },
                |client_id| *client_id == self.core.client_id,
            )
    }

    fn merge_pending_instruments_for_reports(&self) {
        if let Some(pending) = self.instruments_pending.borrow().as_ref() {
            self.http_client
                .merge_fresh_instruments(pending.clone(), drop);
        }
    }

    fn cached_report_oid(&self, cmd: &GenerateOrderStatusReport) -> Option<u64> {
        if cmd.venue_order_id.is_some() {
            return None;
        }

        cmd.client_order_id.and_then(|client_order_id| {
            self.core
                .cache()
                .venue_order_id(&client_order_id)
                .and_then(|value| value.as_str().parse().ok())
        })
    }

    fn cached_reduce_only_fill_cloid(&self, cmd: &GenerateFillReports) -> Option<Cloid> {
        cmd.correlation_id?;
        let venue_order_id = cmd.venue_order_id?;
        let cache = self.core.cache();
        let client_order_id = cache.client_order_id(&venue_order_id)?;
        let order = cache.order(client_order_id)?;
        if order.is_reduce_only()
            && order.account_id() == Some(self.core.account_id)
            && order.venue_order_id() == Some(venue_order_id)
            && cmd
                .instrument_id
                .is_none_or(|id| id == order.instrument_id())
        {
            self.http_client
                .cached_client_order_id_cloid(client_order_id)
                .or_else(|| {
                    (!order.init_event().reconciliation)
                        .then(|| Cloid::from_client_order_id(*client_order_id))
                })
                .or_else(|| Cloid::from_hex(client_order_id.as_str()).ok())
        } else {
            None
        }
    }

    fn get_account_address(&self) -> anyhow::Result<String> {
        self.http_client
            .get_account_address()
            .context("failed to get account address from HTTP client")
    }

    fn spawn_task<F>(&self, description: &'static str, fut: F) -> bool
    where
        F: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let future = async move {
            if let Err(e) = fut.await {
                log::warn!("{description} failed: {e:?}");
            }
        };

        match self.pending_tasks.spawn(future) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("Skipping Hyperliquid {description} after shutdown began: {e}");
                false
            }
        }
    }

    async fn start_scheduled_cancel(&self) -> anyhow::Result<()> {
        let Some(timeout_secs) = self.config.scheduled_cancel_timeout_secs else {
            return Ok(());
        };

        let timeout = Duration::from_secs(timeout_secs);
        let refresh_interval = timeout / 3;
        refresh_scheduled_cancel(&self.http_client, self.clock, timeout, refresh_interval)
            .await
            .context("failed to arm Hyperliquid scheduled cancellation")?;

        let http_client = self.http_client.clone();
        let ws_client = self.ws_client.clone();
        let clock = self.clock;
        let cancellation = self.session_tasks.cancellation_token();
        self.session_tasks.spawn(async move {
            run_scheduled_cancel_refresh(refresh_interval, &cancellation, &ws_client, || {
                refresh_scheduled_cancel(&http_client, clock, timeout, refresh_interval)
            })
            .await;
        })?;

        log::info!("Scheduled cancellation armed: timeout_secs={timeout_secs}");
        Ok(())
    }

    fn start_outcome_settlement_poll(&self) -> anyhow::Result<()> {
        if !self
            .config
            .product_types
            .contains(&HyperliquidProductType::Outcome)
        {
            return Ok(());
        }

        let poll_secs = self.config.outcome_settlement_poll_secs;
        if poll_secs == 0 {
            log::debug!("Outcome settlement polling disabled by config");
            return Ok(());
        }

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let tracker = self.outcome_settlement_tracker.clone();
        let account_id = self.core.account_id;
        let account_address = self.get_account_address()?;
        let clock = self.clock;

        self.session_tasks.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(poll_secs));
            interval.tick().await;

            loop {
                interval.tick().await;

                let meta = match http_client.get_outcome_meta().await {
                    Ok(meta) => meta,
                    Err(e) => {
                        log::warn!("Outcome meta poll failed: {e}");
                        continue;
                    }
                };

                let settlements = derive_outcome_settlements(&meta);
                if settlements.is_empty() {
                    continue;
                }

                let spot_json = match http_client
                    .info_spot_clearinghouse_state(&account_address)
                    .await
                {
                    Ok(value) => value,
                    Err(e) => {
                        log::warn!("Settlement dispatch skipped: spot state fetch failed: {e}");
                        continue;
                    }
                };
                let spot_state: SpotClearinghouseState = match serde_json::from_value(spot_json) {
                    Ok(state) => state,
                    Err(e) => {
                        log::warn!("Settlement dispatch skipped: spot state parse failed: {e}");
                        continue;
                    }
                };

                let ts = clock.get_time_ns();
                let fills = {
                    let mut guard = tracker.lock();
                    build_settlement_fills(
                        &settlements,
                        &spot_state,
                        &meta,
                        &http_client,
                        &mut guard,
                        account_id,
                        ts,
                    )
                };

                for fill in fills {
                    log::debug!(
                        "Dispatching outcome settlement fill: instrument={}, price={}, qty={}",
                        fill.instrument_id,
                        fill.last_px,
                        fill.last_qty,
                    );
                    emitter.send_fill_report(fill);
                }
            }
        })?;

        Ok(())
    }

    fn abort_pending_tasks(&self) {
        self.pending_tasks.abort();
    }

    fn begin_session_shutdown(&self) {
        self.session_tasks.begin_shutdown();
        self.ws_client.begin_shutdown();
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.begin_session_shutdown();
        self.pending_tasks.begin_shutdown();

        if let Err(e) = self.ws_client.disconnect().await {
            self.shutdown_errors
                .push(format!("Hyperliquid WebSocket shutdown failed: {e}"));
        }

        if let Err(e) = self.await_session_tasks().await {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = self.await_pending_tasks().await {
            self.shutdown_errors.push(e.to_string());
        }

        self.core.clear_session_established();

        if !self.shutdown_errors.is_empty() {
            anyhow::bail!(std::mem::take(&mut self.shutdown_errors).join("; "));
        }
        Ok(())
    }

    async fn await_pending_tasks(&self) -> anyhow::Result<()> {
        self.pending_tasks.begin_shutdown();
        self.pending_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate Hyperliquid execution tasks: {e}"))?;
        Ok(())
    }

    async fn await_session_tasks(&self) -> anyhow::Result<()> {
        self.session_tasks.begin_shutdown();
        self.session_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| {
                anyhow::anyhow!("Failed to terminate Hyperliquid execution session tasks: {e}")
            })?;
        Ok(())
    }
}

impl HyperliquidExecutionClient {
    fn subscribe_instruments(&mut self) {
        if self.instrument_subscription.is_some() {
            return;
        }

        let http_client = self.http_client.clone();
        let ws_client = self.ws_client.clone();
        let instruments_pending = Rc::clone(&self.instruments_pending);
        self.instrument_subscription = Some(InstrumentSubscription::new(
            get_instruments_pattern(self.venue()),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                Self::apply_instrument(
                    &http_client,
                    &ws_client,
                    &instruments_pending,
                    instrument.clone(),
                );
            }),
        ));
    }

    fn apply_instrument(
        http_client: &HyperliquidHttpClient,
        ws_client: &HyperliquidWebSocketClient,
        instruments_pending: &RefCell<Option<Vec<InstrumentAny>>>,
        instrument: InstrumentAny,
    ) {
        if let Some(pending) = instruments_pending.borrow_mut().as_mut() {
            // Batch the startup drain to avoid cloning growing caches for every instrument
            pending.push(instrument);
            return;
        }

        Self::merge_instrument_definitions(http_client, ws_client, vec![instrument]);
    }

    fn merge_instrument_definitions(
        http_client: &HyperliquidHttpClient,
        ws_client: &HyperliquidWebSocketClient,
        instruments: Vec<InstrumentAny>,
    ) {
        http_client.merge_fresh_instruments(instruments, |mut fresh| {
            let cached = ws_client.instruments_cache();
            let cached = cached.load();
            fresh.retain(|instrument| {
                cached
                    .get(&instrument.raw_symbol().inner())
                    .is_none_or(|previous| !previous.same_definition(instrument))
            });

            ws_client.merge_instruments(&fresh);
        });
    }
}

#[async_trait(?Send)]
impl ExecutionClient for HyperliquidExecutionClient {
    fn supports_order_status_query(&self, instrument_id: InstrumentId) -> bool {
        self.http_client.allows_instrument(instrument_id)
    }

    fn provides_bulk_position_coverage(&self, instrument_id: InstrumentId) -> bool {
        self.http_client.allows_instrument(instrument_id)
    }

    fn is_connected(&self) -> bool {
        self.core.session_established()
    }

    fn client_id(&self) -> ClientId {
        self.core.client_id
    }

    fn account_id(&self) -> AccountId {
        self.core.account_id
    }

    fn venue(&self) -> Venue {
        *HYPERLIQUID_VENUE
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    fn requires_authoritative_fills(&self) -> bool {
        true
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    fn generate_account_state(
        &self,
        balances: Vec<AccountBalance>,
        margins: Vec<MarginBalance>,
        reported: bool,
        ts_event: UnixNanos,
        info: Option<Params>,
    ) -> anyhow::Result<()> {
        self.emitter
            .emit_account_state(balances, margins, reported, ts_event, info);
        Ok(())
    }

    /// Registers an instrument published by the data client so a market listed
    /// after this client bootstrapped becomes submittable without a restart.
    ///
    /// Before bootstrap, updates are buffered for batch caching.
    ///
    /// The HTTP client takes the venue asset index from the instrument's `info`
    /// map. WebSocket submissions sign through `&self.http_client`, so that one
    /// write serves both submission paths.
    fn on_instrument(&mut self, instrument: InstrumentAny) {
        Self::apply_instrument(
            &self.http_client,
            &self.ws_client,
            &self.instruments_pending,
            instrument,
        );
    }

    fn start(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.core.is_started() {
            return Ok(());
        }

        let sender = get_exec_event_sender();
        self.emitter.set_sender(sender);
        self.core.set_started();

        log::info!(
            "Started: client_id={}, account_id={}, environment={:?}, vault_address={:?}, proxy_url={:?}",
            self.core.client_id,
            self.core.account_id,
            self.config.environment,
            self.config.vault_address,
            self.config.proxy_url,
        );

        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        if self.instrument_subscription.take().is_some() {
            // The subscription can miss instrument updates until the next bootstrap
            self.instruments_pending
                .borrow_mut()
                .get_or_insert_default();
        }

        if self.core.is_stopped() && !self.core.session_established() {
            return Ok(());
        }

        log::info!("Stopping Hyperliquid execution client");

        self.ws_client.begin_shutdown();
        self.session_tasks.abort();
        self.abort_pending_tasks();

        self.core.set_stopped();
        self.core.clear_session_established();

        log::info!("Hyperliquid execution client stopped");
        Ok(())
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        let order = self.core.cache().try_order_owned(&cmd.client_order_id)?;

        if order.is_closed() {
            log::warn!("Cannot submit closed order {}", order.client_order_id());
            return Ok(());
        }

        if let Err(e) = self.validate_order_submission(&order) {
            let reason = submission_validation_reason(&e, ToString::to_string);

            self.emitter
                .emit_order_denied(&order, &reason, Some(cmd.command_id));
            return Ok(());
        }

        let http_client = self.http_client.clone();
        let symbol = order.instrument_id().symbol.inner();

        // Complete venue conversion before emitting OrderSubmitted
        let asset = match http_client.get_asset_index_for_symbol(symbol) {
            Some(a) => a,
            None => {
                self.emitter.emit_order_denied(
                    &order,
                    &OrderDeniedReason::InstrumentNotFound {
                        instrument_id: order.instrument_id(),
                    }
                    .to_string(),
                    Some(cmd.command_id),
                );
                return Ok(());
            }
        };

        let price_decimals = http_client.get_price_precision_for_symbol(symbol);

        let conversion = self
            .resolve_slippage_bps(cmd.params.as_ref())
            .map_err(anyhow::Error::from)
            .and_then(|slippage_bps| {
                let request = order_to_hyperliquid_request_with_optional_decimals(
                    &order,
                    asset,
                    price_decimals,
                    self.config.normalize_prices,
                    slippage_bps,
                    None,
                )?;
                Ok((slippage_bps, request))
            });

        let (slippage_bps, mut hyperliquid_order) = match conversion {
            Ok(converted) => converted,
            Err(e) => {
                let reason =
                    submission_validation_reason(&e, |e| format!("Order conversion failed: {e}"));
                self.emitter
                    .emit_order_denied(&order, &reason, Some(cmd.command_id));
                return Ok(());
            }
        };
        let task_spawner = match self.pending_tasks.spawner() {
            Ok(spawner) => spawner,
            Err(e) => {
                log::warn!("Skipping Hyperliquid submit_order after shutdown began: {e}");
                self.emitter.emit_order_denied(
                    &order,
                    &OrderDeniedReason::SubmitFailed {
                        detail: TASK_SHUTDOWN_DENIAL_REASON.to_string(),
                    }
                    .to_string(),
                    Some(cmd.command_id),
                );
                return Ok(());
            }
        };
        let cloid = http_client
            .cached_client_order_id_cloid(&order.client_order_id())
            .unwrap_or_else(|| Cloid::from_client_order_id(order.client_order_id()));
        hyperliquid_order.cloid = Some(cloid);

        match self.quote_converted_size(&order) {
            Ok(Some(base_size)) => hyperliquid_order.size = base_size,
            Ok(None) => {}
            Err(reason) => {
                self.emitter
                    .emit_order_denied(&order, &reason.to_string(), Some(cmd.command_id));
                return Ok(());
            }
        }

        match self.resolve_limit_price(
            &order,
            hyperliquid_order.price,
            price_decimals,
            slippage_bps,
        ) {
            Ok(price) => hyperliquid_order.price = price,
            Err(reason) => {
                self.emitter
                    .emit_order_denied(&order, &reason.to_string(), Some(cmd.command_id));
                return Ok(());
            }
        }

        log::debug!(
            "Submitting order: id={}, type={:?}, side={:?}, price={}, size={}, kind={:?}",
            order.client_order_id(),
            order.order_type(),
            order.order_side(),
            hyperliquid_order.price,
            hyperliquid_order.size,
            hyperliquid_order.kind,
        );

        let command_id = cmd.command_id;
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let ws_client = self.ws_client.clone();
        let cloid_hex = Ustr::from(&cloid.to_hex());
        let dispatch_state = self.ws_dispatch_state.clone();
        let nested_spawner = task_spawner.clone();
        let builder = self.http_client.builder_attribution();
        let denied_order = order.clone();

        if let Err(e) = task_spawner.spawn(async move {
            http_client.cache_client_order_id_cloid(order.client_order_id(), cloid);
            ws_client.cache_order_cloid_mapping(
                cloid_hex,
                order.client_order_id(),
                Some(hyperliquid_order.reduce_only),
            );
            register_order_context_into(&dispatch_state, &order);
            emitter.emit_order_submitted(&order, Some(command_id));

            let action = HyperliquidExchangeAction::Order {
                orders: vec![hyperliquid_order],
                grouping: HyperliquidExchangeGrouping::Na,
                builder,
            };
            let rejection_route = PostRejectionRoute::new(
                &emitter,
                &ws_client,
                &http_client,
                dispatch_state.clone(),
                nested_spawner,
                Some(command_id),
            );

            match ws_client
                .post_action_command(&http_client, &action)
                .await
                .map_err(classify_post_failure)
            {
                Ok(response) => {
                    if let Some(reason) = extract_inner_error(&response) {
                        rejection_route.emit_once(&order, &reason, clock.get_time_ns(), &cloid_hex);
                    }
                }
                Err(CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason)) => {
                    rejection_route.emit_once(&order, &reason, clock.get_time_ns(), &cloid_hex);
                }
                Err(CommandFailure::Ambiguous(reason)) => {
                    log::warn!(
                        "Submit outcome unknown for {}: {reason}; awaiting reconciliation",
                        order.client_order_id()
                    );
                }
            }
            rejection_route.resolve_without_post_rejection(&order, clock.get_time_ns(), &cloid_hex);
        }) {
            log::warn!("Skipping Hyperliquid submit_order after shutdown began: {e}");
            self.emitter.emit_order_denied(
                &denied_order,
                &OrderDeniedReason::SubmitFailed {
                    detail: TASK_SHUTDOWN_DENIAL_REASON.to_string(),
                }
                .to_string(),
                Some(command_id),
            );
        }

        Ok(())
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        log::debug!(
            "Submitting order list with {} orders",
            cmd.order_list.client_order_ids.len()
        );

        let http_client = self.http_client.clone();
        let slippage_bps = self.resolve_slippage_bps(cmd.params.as_ref());

        let orders = self.core.get_orders_for_list(&cmd.order_list)?;

        let mut valid_orders = Vec::new();
        let mut hyperliquid_orders = Vec::new();
        let mut denials = Vec::new();

        for order in &orders {
            match self.list_order_request(order, slippage_bps.clone()) {
                Ok(request) => {
                    hyperliquid_orders.push(request);
                    valid_orders.push(order.clone());
                }
                Err(e) => {
                    let reason = submission_validation_reason(&e, |e| {
                        format!("Order conversion failed: {e}")
                    });

                    denials.push((order.clone(), reason));
                }
            }
        }

        // Linked orders submit together or not at all: a denied entry would leave
        // orphan exits, and a denied exit would leave the others unprotected.
        if !denials.is_empty() && has_linked_orders(&orders) {
            let reason = OrderDeniedReason::OrderListDenied {
                order_list_id: cmd.order_list.id,
            }
            .to_string();

            denials.extend(valid_orders.drain(..).map(|order| (order, reason.clone())));
        }

        for (order, reason) in &denials {
            self.emitter
                .emit_order_denied(order, reason, Some(cmd.command_id));
        }

        if valid_orders.is_empty() {
            log::warn!("No valid orders to submit in order list");
            return Ok(());
        }

        let task_spawner = match self.pending_tasks.spawner() {
            Ok(spawner) => spawner,
            Err(e) => {
                log::warn!("Skipping Hyperliquid submit_order_list after shutdown began: {e}");

                for order in &valid_orders {
                    self.emitter.emit_order_denied(
                        order,
                        &OrderDeniedReason::SubmitFailed {
                            detail: TASK_SHUTDOWN_DENIAL_REASON.to_string(),
                        }
                        .to_string(),
                        Some(cmd.command_id),
                    );
                }
                return Ok(());
            }
        };
        let denied_orders = valid_orders.clone();

        let grouping = determine_order_list_grouping(&valid_orders);
        log::debug!("Order list grouping: {grouping:?}");
        let (mut valid_orders, mut hyperliquid_orders) =
            order_normal_tpsl_submission(valid_orders, hyperliquid_orders, grouping);

        let (submission_grouping, staged_children) = if grouping
            == HyperliquidExchangeGrouping::NormalTpsl
        {
            let slippage_bps = slippage_bps.expect("validated order list has resolved slippage");
            let parent = valid_orders.remove(0);
            let parent_request = hyperliquid_orders.remove(0);

            let children = valid_orders
                .drain(..)
                .zip(hyperliquid_orders.drain(..))
                .map(|(order, request)| StagedBracketChild {
                    order,
                    request,
                    slippage_bps,
                })
                .collect();

            let staged_children = Some((parent.client_order_id(), children));
            valid_orders.push(parent);
            hyperliquid_orders.push(parent_request);
            (HyperliquidExchangeGrouping::Na, staged_children)
        } else {
            (grouping, None)
        };

        let command_id = cmd.command_id;
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let ws_client = self.ws_client.clone();
        let dispatch_state = self.ws_dispatch_state.clone();
        let staged_brackets = self.staged_brackets.clone();
        let builder = self.http_client.builder_attribution();
        let nested_spawner = task_spawner.clone();

        if let Err(e) = task_spawner.spawn(async move {
            if let Some((parent_id, children)) = staged_children {
                staged_brackets.lock().stage(parent_id, children);
            }

            for (order, request) in valid_orders.iter().zip(hyperliquid_orders.iter()) {
                let cloid = request.cloid.expect("order conversion must set a CLOID");
                http_client.cache_client_order_id_cloid(order.client_order_id(), cloid);
                ws_client.cache_order_cloid_mapping(
                    Ustr::from(&cloid.to_hex()),
                    order.client_order_id(),
                    Some(request.reduce_only),
                );
                register_order_context_into(&dispatch_state, order);
                emitter.emit_order_submitted(order, Some(command_id));
            }

            post_order_batch(
                "Order list",
                valid_orders,
                hyperliquid_orders,
                submission_grouping,
                builder,
                &emitter,
                &ws_client,
                &http_client,
                dispatch_state,
                staged_brackets,
                clock,
                nested_spawner,
                Some(command_id),
            )
            .await;
        }) {
            log::warn!("Skipping Hyperliquid submit_order_list after shutdown began: {e}");

            for order in &denied_orders {
                self.emitter.emit_order_denied(
                    order,
                    &OrderDeniedReason::SubmitFailed {
                        detail: TASK_SHUTDOWN_DENIAL_REASON.to_string(),
                    }
                    .to_string(),
                    Some(command_id),
                );
            }
        }

        Ok(())
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        log::debug!("Modifying order: {cmd}");

        let client_order_id = cmd.client_order_id;
        let venue_order_id = cmd
            .venue_order_id
            .or_else(|| self.core.cache().venue_order_id(&client_order_id).copied());

        let order = match self.core.cache().order(&client_order_id).map(|o| o.clone()) {
            Some(o) => o,
            None => {
                let reason = "order not found in cache";
                log::warn!("Cannot modify order {client_order_id}: {reason}");
                self.emitter.emit_order_modify_denied_event(
                    cmd.strategy_id,
                    cmd.instrument_id,
                    client_order_id,
                    venue_order_id,
                    reason,
                    self.clock.get_time_ns(),
                    Some(cmd.command_id),
                );
                return Ok(());
            }
        };

        if !self.http_client.allows_instrument(cmd.instrument_id)
            || !self.http_client.allows_instrument(order.instrument_id())
        {
            emit_modify_failure(
                &self.emitter,
                &cmd,
                venue_order_id,
                CommandFailure::not_sent("Order outside execution product scope"),
                self.clock.get_time_ns(),
            );
            return Ok(());
        }

        let http_client = self.http_client.clone();
        let symbol = cmd.instrument_id.symbol.inner();
        let should_normalize = self.config.normalize_prices;

        // A modify replaces a base-denominated size, and a quote target cannot
        // be reconciled against the venue's base-denominated fill reports.
        if order.is_quote_quantity() {
            let reason =
                "quote-denominated quantity orders cannot be modified; cancel and resubmit";
            log::warn!("Cannot modify order {client_order_id}: {reason}");
            self.emitter.emit_order_modify_denied_event(
                cmd.strategy_id,
                cmd.instrument_id,
                client_order_id,
                venue_order_id,
                reason,
                self.clock.get_time_ns(),
                Some(cmd.command_id),
            );
            return Ok(());
        }

        let modify_target = match http_client.unique_cached_client_order_id_cloid(&client_order_id)
        {
            Some(cloid) => HyperliquidExchangeModifyTarget::Cloid(cloid),
            None => {
                let Some(venue_order_id) = venue_order_id.as_ref() else {
                    let reason = "venue_order_id or unique cached CLOID is required for modify";
                    log::warn!("Cannot modify order {client_order_id}: {reason}");
                    self.emitter.emit_order_modify_denied_event(
                        cmd.strategy_id,
                        cmd.instrument_id,
                        client_order_id,
                        None,
                        reason,
                        self.clock.get_time_ns(),
                        Some(cmd.command_id),
                    );
                    return Ok(());
                };

                match HyperliquidExchangeModifyTarget::from_venue_order_id(venue_order_id) {
                    Ok(target) => target,
                    Err(e) => {
                        let reason =
                            format!("Failed to parse venue_order_id '{venue_order_id}': {e}");
                        log::warn!("{reason}");
                        self.emitter.emit_order_modify_denied_event(
                            cmd.strategy_id,
                            cmd.instrument_id,
                            client_order_id,
                            Some(*venue_order_id),
                            &reason,
                            self.clock.get_time_ns(),
                            Some(cmd.command_id),
                        );
                        return Ok(());
                    }
                }
            }
        };
        let old_venue_order_id = venue_order_id.filter(|id| id.as_str().parse::<u64>().is_ok());

        if matches!(modify_target, HyperliquidExchangeModifyTarget::Cloid(_))
            && old_venue_order_id.is_none()
        {
            let reason = "cached venue_order_id is required for CLOID modify";
            log::warn!("Cannot modify order {client_order_id}: {reason}");
            self.emitter.emit_order_modify_denied_event(
                cmd.strategy_id,
                cmd.instrument_id,
                client_order_id,
                venue_order_id,
                reason,
                self.clock.get_time_ns(),
                Some(cmd.command_id),
            );
            return Ok(());
        }

        // Hyperliquid modify is cancel-replace; subtract filled to avoid overfill.
        let target_total_qty = cmd.quantity.unwrap_or(order.quantity());
        let filled_qty = order.filled_qty();
        if target_total_qty <= filled_qty {
            let reason =
                format!("modify quantity {target_total_qty} not greater than filled {filled_qty}",);
            log::warn!("Cannot modify order {}: {reason}", cmd.client_order_id);

            self.emitter.emit_order_modify_denied_event(
                cmd.strategy_id,
                cmd.instrument_id,
                client_order_id,
                venue_order_id,
                &reason,
                self.clock.get_time_ns(),
                Some(cmd.command_id),
            );
            return Ok(());
        }

        let quantity = target_total_qty - filled_qty;
        let price_decimals = http_client.get_price_precision_for_symbol(symbol);
        let asset = match http_client.get_asset_index_for_symbol(symbol) {
            Some(a) => a,
            None => {
                emit_modify_failure(
                    &self.emitter,
                    &cmd,
                    venue_order_id,
                    CommandFailure::not_sent(format!("Asset index not found for symbol {symbol}")),
                    self.clock.get_time_ns(),
                );
                return Ok(());
            }
        };

        // Build base request from cached order (derives slippage-adjusted
        // limit for trigger-market types like StopMarket/MarketIfTouched)
        let conversion = self
            .resolve_slippage_bps(cmd.params.as_ref())
            .map_err(anyhow::Error::from)
            .and_then(|slippage_bps| {
                let request = order_to_hyperliquid_request_with_optional_decimals(
                    &order,
                    asset,
                    price_decimals,
                    should_normalize,
                    slippage_bps,
                    None,
                )?;
                Ok((slippage_bps, request))
            });

        let mut hyperliquid_order = match conversion {
            Ok((slippage_bps, mut req)) => {
                let applied = (|| -> anyhow::Result<()> {
                    if let Some(p) = cmd.price.or(order.price()) {
                        req.price = normalize_or_validate_wire_price(
                            p.as_decimal(),
                            "Price",
                            price_decimals,
                            should_normalize,
                        )?;
                    } else if let Some(tp) = cmd.trigger_price {
                        // Trigger changed but no explicit price: re-derive the
                        // slippage-adjusted limit from the new trigger
                        let is_buy = order.order_side() == OrderSide::Buy;
                        req.price = derive_trigger_limit_price(
                            tp.as_decimal(),
                            is_buy,
                            price_decimals.unwrap_or(2),
                            slippage_bps,
                        );
                    }

                    validate_derived_price(order.order_type(), req.price)?;
                    req.size = quantity.as_decimal().normalize();

                    if let (Some(tp), HyperliquidExchangeOrderKind::Trigger { trigger }) =
                        (cmd.trigger_price, &mut req.kind)
                    {
                        trigger.trigger_px = normalize_or_validate_wire_price(
                            tp.as_decimal(),
                            "Trigger price",
                            price_decimals,
                            should_normalize,
                        )?;
                    }
                    Ok(())
                })();

                match applied {
                    Ok(()) => req,
                    Err(e) => {
                        emit_modify_failure(
                            &self.emitter,
                            &cmd,
                            venue_order_id,
                            CommandFailure::not_sent(format!(
                                "Order conversion failed for modify: {e}"
                            )),
                            self.clock.get_time_ns(),
                        );
                        return Ok(());
                    }
                }
            }
            Err(e) => {
                emit_modify_failure(
                    &self.emitter,
                    &cmd,
                    venue_order_id,
                    CommandFailure::not_sent(format!("Order conversion failed for modify: {e}")),
                    self.clock.get_time_ns(),
                );
                return Ok(());
            }
        };
        let cached_cloid_before_modify = http_client.cached_client_order_id_cloid(&client_order_id);
        let cloid = http_client.get_or_generate_client_order_id_cloid(order.client_order_id());
        let generated_modify_cloid = cached_cloid_before_modify
            .is_none()
            .then_some((client_order_id, cloid));
        hyperliquid_order.cloid = Some(cloid);

        let dispatch_state = self.ws_dispatch_state.clone();
        let ws_client = self.ws_client.clone();

        if let Some(cloid) = hyperliquid_order.cloid {
            http_client.cache_client_order_id_cloid(client_order_id, cloid);
            ws_client.cache_order_cloid_mapping(
                Ustr::from(&cloid.to_hex()),
                client_order_id,
                Some(hyperliquid_order.reduce_only),
            );
        }

        // Register on the command thread so concurrent tasks cannot stash a request
        // onto another modify intent. Failed admission clears only this generation.
        let modify_generation = old_venue_order_id.map(|old_venue_order_id| {
            let generation = dispatch_state.mark_pending_modify(
                client_order_id,
                old_venue_order_id,
                target_total_qty,
                Some(cmd.command_id),
            );
            // The promotion uses this request to reduce a replacement after an in-flight fill
            dispatch_state.stash_modify_request(client_order_id, hyperliquid_order.clone());
            generation
        });

        let emitter = self.emitter.clone();
        let clock = self.clock;
        let command = cmd.clone();

        if !self.spawn_task("modify_order", async move {
            let action = HyperliquidExchangeAction::Modify {
                modify: HyperliquidExchangeModifyOrderRequest {
                    oid: modify_target,
                    order: hyperliquid_order,
                },
            };

            let failure = match ws_client
                .post_action_command(&http_client, &action)
                .await
                .map_err(classify_post_failure)
            {
                Ok(response) => extract_inner_error(&response).map(CommandFailure::venue_rejected),
                Err(failure) => Some(failure),
            };

            if let Some(failure) = failure {
                if !matches!(failure, CommandFailure::Ambiguous(_)) {
                    if let Some(generation) = modify_generation {
                        dispatch_state.clear_modify_generation(&client_order_id, generation);
                    }
                    remove_generated_modify_cloid(&http_client, &ws_client, generated_modify_cloid);
                }
                emit_modify_failure(
                    &emitter,
                    &command,
                    venue_order_id,
                    failure,
                    clock.get_time_ns(),
                );
            }
            Ok(())
        }) {
            if let Some(generation) = modify_generation {
                self.ws_dispatch_state
                    .clear_modify_generation(&client_order_id, generation);
            }
            remove_generated_modify_cloid(
                &self.http_client,
                &self.ws_client,
                generated_modify_cloid,
            );
            emit_modify_failure(
                &self.emitter,
                &cmd,
                venue_order_id,
                CommandFailure::not_sent(TASK_SHUTDOWN_DENIAL_REASON),
                self.clock.get_time_ns(),
            );
        }

        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        log::debug!("Cancelling order: {cmd}");

        let emitter = self.emitter.clone();
        let clock = self.clock;
        let client_order_id = cmd.client_order_id;
        let strategy_id = cmd.strategy_id;
        let instrument_id = cmd.instrument_id;
        let venue_order_id = cmd.venue_order_id;
        let symbol = cmd.instrument_id.symbol.inner();
        let fast = can_fast_cancel_order(
            self.core
                .cache()
                .order(&client_order_id)
                .as_ref()
                .map(|order| order.order_type()),
        )
        .then_some(true);
        let entry = CancelEntry {
            command_id: cmd.command_id,
            strategy_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            symbol,
            fast: fast.is_some(),
        };

        if !self.http_client.allows_instrument(instrument_id) {
            emit_cancel_failure(
                &emitter,
                &entry,
                CommandFailure::not_sent("Order outside execution product scope"),
                clock.get_time_ns(),
            );
            return Ok(());
        }

        if let Some(order) = self
            .staged_brackets
            .lock()
            .cancel_child(&cmd.client_order_id)
        {
            self.emitter.emit_order_canceled(
                &order,
                None,
                self.clock.get_time_ns(),
                Some(cmd.command_id),
            );
            return Ok(());
        }

        let http_client = self.http_client.clone();
        let ws_client = self.ws_client.clone();
        let rejected_entry = entry.clone();

        if !self.spawn_task("cancel_order", async move {
            let asset = match http_client.get_asset_index_for_symbol(symbol) {
                Some(a) => a,
                None => {
                    emit_cancel_failure(
                        &emitter,
                        &entry,
                        CommandFailure::not_sent(format!(
                            "Asset index not found for symbol {symbol}"
                        )),
                        clock.get_time_ns(),
                    );
                    return Ok(());
                }
            };

            let action =
                if let Some(cloid) = http_client.cached_client_order_id_cloid(&client_order_id) {
                    HyperliquidExchangeAction::CancelByCloid {
                        cancels: vec![HyperliquidExchangeCancelByCloidRequest { asset, cloid }],
                        fast,
                    }
                } else if let Some(venue_order_id) = venue_order_id {
                    match venue_order_id.as_str().parse::<u64>() {
                        Ok(oid) => HyperliquidExchangeAction::Cancel {
                            cancels: vec![HyperliquidExchangeCancelOrderRequest { asset, oid }],
                            fast,
                        },
                        Err(_) => {
                            emit_cancel_failure(
                                &emitter,
                                &entry,
                                CommandFailure::not_sent("Invalid venue order ID format"),
                                clock.get_time_ns(),
                            );
                            return Ok(());
                        }
                    }
                } else {
                    let cloid = http_client.get_or_generate_client_order_id_cloid(client_order_id);
                    HyperliquidExchangeAction::CancelByCloid {
                        cancels: vec![HyperliquidExchangeCancelByCloidRequest { asset, cloid }],
                        fast,
                    }
                };

            let failure = match ws_client
                .post_action_command(&http_client, &action)
                .await
                .map_err(classify_post_failure)
            {
                Ok(response) => extract_inner_error(&response).map(CommandFailure::venue_rejected),
                Err(failure) => Some(failure),
            };

            if let Some(failure) = failure {
                emit_cancel_failure(&emitter, &entry, failure, clock.get_time_ns());
            }
            Ok(())
        }) {
            emit_cancel_failure(
                &self.emitter,
                &rejected_entry,
                CommandFailure::not_sent(TASK_SHUTDOWN_DENIAL_REASON),
                self.clock.get_time_ns(),
            );
        }

        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        log::debug!("Cancelling all orders: {cmd}");

        let cache = self.core.cache();
        let open_orders = cache.orders_open(
            Some(&self.core.venue),
            Some(&cmd.instrument_id),
            None,
            None,
            cmd.order_side,
        );

        if open_orders.is_empty() {
            log::debug!("No open orders to cancel for {:?}", cmd.instrument_id);
            return Ok(());
        }

        let cancel_all_id = cmd.causation_id.unwrap_or(cmd.command_id);
        let symbol = cmd.instrument_id.symbol.inner();
        let instrument_id = cmd.instrument_id;
        let strategy_id = cmd.strategy_id;
        let entries: Vec<CancelEntry> = open_orders
            .iter()
            .map(|o| CancelEntry {
                command_id: cancel_all_id,
                strategy_id,
                instrument_id,
                client_order_id: o.client_order_id(),
                venue_order_id: o.venue_order_id(),
                symbol,
                fast: can_fast_cancel_order(Some(o.order_type())),
            })
            .collect();

        let emitter = self.emitter.clone();
        let clock = self.clock;

        if !self.http_client.allows_instrument(instrument_id) {
            for entry in &entries {
                emit_cancel_failure(
                    &emitter,
                    entry,
                    CommandFailure::not_sent("Order outside execution product scope"),
                    clock.get_time_ns(),
                );
            }
            return Ok(());
        }

        let http_client = self.http_client.clone();
        let ws_client = self.ws_client.clone();
        let rejected_entries = entries.clone();

        if !self.spawn_task("cancel_all_orders", async move {
            let asset = match http_client.get_asset_index_for_symbol(symbol) {
                Some(a) => a,
                None => {
                    for entry in &entries {
                        emit_cancel_failure(
                            &emitter,
                            entry,
                            CommandFailure::not_sent(format!(
                                "Asset index not found for symbol {symbol}"
                            )),
                            clock.get_time_ns(),
                        );
                    }
                    return Ok(());
                }
            };

            let mut cancel_dispatch = CancelDispatch::new();

            for entry in &entries {
                if let Err(failure) = cancel_dispatch.push(entry, asset, &http_client) {
                    emit_cancel_failure(&emitter, entry, failure, clock.get_time_ns());
                }
            }

            if cancel_dispatch.is_empty() {
                return Ok(());
            }

            submit_cancel_dispatch(
                "Cancel-all",
                cancel_dispatch,
                &ws_client,
                &http_client,
                &emitter,
                clock,
            )
            .await;

            Ok(())
        }) {
            for entry in &rejected_entries {
                emit_cancel_failure(
                    &self.emitter,
                    entry,
                    CommandFailure::not_sent(TASK_SHUTDOWN_DENIAL_REASON),
                    self.clock.get_time_ns(),
                );
            }
        }

        Ok(())
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        log::debug!("Batch cancelling orders: {cmd}");

        if cmd.cancels.is_empty() {
            log::debug!("No orders to cancel in batch");
            return Ok(());
        }

        let cache = self.core.cache();
        let entries: Vec<CancelEntry> = cmd
            .cancels
            .iter()
            .map(|c| CancelEntry {
                command_id: c.command_id,
                strategy_id: c.strategy_id,
                instrument_id: c.instrument_id,
                client_order_id: c.client_order_id,
                venue_order_id: c.venue_order_id,
                symbol: c.instrument_id.symbol.inner(),
                fast: can_fast_cancel_order(
                    cache
                        .order(&c.client_order_id)
                        .as_ref()
                        .map(|order| order.order_type()),
                ),
            })
            .collect();

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let ws_client = self.ws_client.clone();

        let rejected_entries = entries.clone();

        if !self.spawn_task("batch_cancel_orders", async move {
            let mut cancel_dispatch = CancelDispatch::new();

            for entry in &entries {
                if !http_client.allows_instrument(entry.instrument_id) {
                    emit_cancel_failure(
                        &emitter,
                        entry,
                        CommandFailure::not_sent("Order outside execution product scope"),
                        clock.get_time_ns(),
                    );
                    continue;
                }

                let asset = match http_client.get_asset_index_for_symbol(entry.symbol) {
                    Some(a) => a,
                    None => {
                        emit_cancel_failure(
                            &emitter,
                            entry,
                            CommandFailure::not_sent(format!(
                                "Asset index not found for symbol {}",
                                entry.symbol
                            )),
                            clock.get_time_ns(),
                        );
                        continue;
                    }
                };

                if let Err(failure) = cancel_dispatch.push(entry, asset, &http_client) {
                    emit_cancel_failure(&emitter, entry, failure, clock.get_time_ns());
                }
            }

            if cancel_dispatch.is_empty() {
                log::warn!("No valid cancel requests in batch");
                return Ok(());
            }

            submit_cancel_dispatch(
                "Batch cancel",
                cancel_dispatch,
                &ws_client,
                &http_client,
                &emitter,
                clock,
            )
            .await;

            Ok(())
        }) {
            for entry in &rejected_entries {
                emit_cancel_failure(
                    &self.emitter,
                    entry,
                    CommandFailure::not_sent(TASK_SHUTDOWN_DENIAL_REASON),
                    self.clock.get_time_ns(),
                );
            }
        }

        Ok(())
    }

    fn query_account(&self, _cmd: QueryAccount) -> anyhow::Result<()> {
        let http_client = self.http_client.clone();
        let account_address = self.get_account_address()?;
        let emitter = self.emitter.clone();
        let clock = self.clock;

        self.spawn_task("query_account", async move {
            let perp_json = http_client
                .info_clearinghouse_state(&account_address)
                .await
                .context("failed to fetch clearinghouse state")?;

            let perp_state: ClearinghouseState = serde_json::from_value(perp_json)
                .context("failed to deserialize clearinghouse state")?;

            let spot_json = http_client
                .info_spot_clearinghouse_state(&account_address)
                .await
                .context("failed to fetch spot clearinghouse state")?;
            let spot_state: SpotClearinghouseState = serde_json::from_value(spot_json)
                .context("failed to deserialize spot clearinghouse state")?;

            let abstraction = http_client
                .info_user_abstraction(&account_address)
                .await
                .context("failed to fetch user abstraction")?;

            let ts_event = clock.get_time_ns();
            emit_account_state(&emitter, &perp_state, &spot_state, abstraction, ts_event)
        });

        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        log::debug!("Querying order: {cmd}");

        anyhow::ensure!(
            self.http_client.allows_instrument(cmd.instrument_id),
            "Order outside execution product scope"
        );

        let client_order_id = cmd.client_order_id;
        let venue_order_id = match cmd.venue_order_id {
            Some(voi) => Some(voi),
            None => self.core.cache().venue_order_id(&client_order_id).copied(),
        };

        let account_address = self.get_account_address()?;
        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let dispatch_state = self.ws_dispatch_state.clone();
        let clock = self.clock;

        let (cached_order_quantities, recovery_context) = {
            let cache = self.core.cache();

            let order = cache.order(&client_order_id).filter(|order| {
                order.account_id() == Some(self.core.account_id)
                    && order.instrument_id() == cmd.instrument_id
                    && order.strategy_id() == cmd.strategy_id
            });

            let quantities = order.as_ref().map(|order| {
                let oid = order.venue_order_id();

                // A replacement's report covers its leg while the cache keeps the order total
                let filled_qty = matches!(
                    order.venue_order_ids().as_slice(),
                    [id] if Some(**id) == oid
                )
                .then(|| order.filled_qty());
                (oid, order.quantity(), filled_qty)
            });

            let recovery = order
                .filter(|order| order.filled_qty().is_zero() && order.trade_ids().is_empty())
                .and_then(|order| order_fill_recovery(&order, venue_order_id, &dispatch_state))
                .filter(|recovery| recovery.dispatch_venue_order_id == venue_order_id);
            (quantities, recovery)
        };

        self.spawn_task("query_order", async move {
            // Search open orders by cloid first so modify/cancel-replace
            // resolves to the live replacement rather than a stale cached oid.
            // Request errors here are logged, not propagated, so a transient
            // frontendOpenOrders failure does not abort the whole query.
            match http_client
                .request_order_status_report_by_client_order_id(&account_address, &client_order_id)
                .await
            {
                Ok(Some(report)) => {
                    promote_replacement_from_query(
                        &report,
                        &dispatch_state,
                        &emitter,
                        clock.get_time_ns(),
                    );
                    log::debug!("Queried order status for {client_order_id}");
                    emitter.send_order_status_report(report);
                    return Ok(());
                }
                Ok(None) => {}
                Err(e) => {
                    log::warn!(
                        "Failed to query order status for {client_order_id}: {e}; falling back to oid lookup"
                    );
                }
            }

            let result = if let Some(venue_order_id) = venue_order_id {
                let oid: u64 = match venue_order_id.as_str().parse() {
                    Ok(oid) => oid,
                    Err(e) => {
                        log::warn!("Failed to parse venue order ID {venue_order_id}: {e}");
                        return Ok(());
                    }
                };

                http_client
                    .request_order_status_lookup(&account_address, oid)
                    .await
            } else {
                // An order closed before its acceptance arrived is only found by cloid
                http_client
                    .request_order_status_report_by_cloid(&account_address, &client_order_id)
                    .await
            };

            let mut lookup = match result {
                Ok(Some(lookup)) => lookup,
                Ok(None) => {
                    log::debug!("No order status report found for {client_order_id}");
                    return Ok(());
                }
                Err(e) => {
                    log::warn!("Failed to query order status for {client_order_id}: {e}");
                    return Ok(());
                }
            };

            if is_inflight_modify_old_leg_cancel(&dispatch_state, &client_order_id, &lookup.report) {
                log::debug!(
                    "Suppressing stale old-leg Canceled for {client_order_id}: modify in flight"
                );
                return Ok(());
            }

            clamp_reduce_only_report_to_fills(&http_client, &account_address, &mut lookup.report).await;
            let cancel_fills = collect_reduce_only_cancel_fills(
                &http_client,
                &account_address,
                &lookup,
                Some(client_order_id),
            ).await?;
            let mut report = lookup.report;

            // Linking the cancellation clears in-flight retries before the engine checks for fills
            let tracked_cancel = report.order_status == OrderStatus::Canceled
                && report.instrument_id == cmd.instrument_id
                && venue_order_id == Some(report.venue_order_id)
                && cached_order_quantities.is_some_and(|(oid, _, filled_qty)| {
                    oid == venue_order_id && filled_qty.is_some_and(|qty| report.filled_qty <= qty)
                })
                && dispatch_state
                    .cached_venue_order_id(&client_order_id)
                    .is_none_or(|oid| oid == report.venue_order_id);

            link_queried_report(&http_client, &mut report, client_order_id, tracked_cancel);

            let known_quantity = cached_order_quantities
                .filter(|(oid, _, _)| {
                    report.client_order_id == Some(client_order_id)
                        && oid.map_or_else(|| venue_order_id.is_none(), |id| id == report.venue_order_id)
                })
                .map(|(_, quantity, _)| quantity);

            restore_reduce_only_cancel_qty(&mut report, known_quantity);

            if let Some(recovery) = recovery_context {
                recover_query_order_fills(
                    &http_client,
                    &account_address,
                    &report,
                    &recovery,
                    &dispatch_state,
                    &emitter,
                )
                .await?;
            }

            log::debug!(
                "Queried order status for {client_order_id} with oid {}",
                report.venue_order_id
            );

            publish_queried_order_report(&emitter, report, cancel_fills);

            Ok(())
        });

        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        let restart_tasks = !self.pending_tasks.is_open() || !self.session_tasks.is_open();
        if self.core.session_established() && !restart_tasks {
            return Ok(());
        }

        log::info!("Connecting Hyperliquid execution client");

        if restart_tasks {
            self.teardown_partial_connect().await?;
        }

        self.http_client.validate_perp_dexes().await?;

        if restart_tasks {
            self.pending_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start Hyperliquid task generation: {e}"))?;
            self.session_tasks.start_generation().map_err(|e| {
                anyhow::anyhow!("Failed to start Hyperliquid execution session generation: {e}")
            })?;

            self.ws_client.clear_shutdown_signal();
        }
        let ws_client = self.ws_client.clone();
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {
                ws_client.begin_shutdown();
            });

        self.ensure_instruments_initialized_async().await?;
        let ready_bracket_parents = self.restore_staged_brackets().await?;

        let setup = async {
            self.start_scheduled_cancel().await?;
            self.start_ws_stream().await
        }
        .await;

        if let Err(e) = setup {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Hyperliquid execution startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e);
        }

        // Post-WS setup: if any step fails, tear down WS before returning
        if let Err(e) = self.await_account_registered(30.0).await {
            log::warn!("Connect failed after WS started, tearing down: {e}");

            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Hyperliquid execution startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e);
        }

        let session_spawner = self
            .session_tasks
            .spawner()
            .map_err(|e| anyhow::anyhow!("Hyperliquid session task admission is closed: {e}"))?;

        for parent_id in ready_bracket_parents {
            if let Some(children) =
                release_staged_children(&parent_id, &self.staged_brackets, &self.emitter, None)
            {
                spawn_staged_children(
                    children,
                    &self.emitter,
                    &self.ws_client,
                    &self.http_client,
                    self.ws_dispatch_state.clone(),
                    self.staged_brackets.clone(),
                    self.http_client.builder_attribution(),
                    self.clock,
                    &session_spawner,
                    None,
                );
            }
        }

        if let Err(e) = self.start_outcome_settlement_poll() {
            log::warn!("Outcome settlement polling not started: {e}");
        }

        self.start_instrument_refresh()?;

        self.core.set_session_established();
        setup_guard.disarm();

        log::info!("Connected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        log::info!("Disconnecting Hyperliquid execution client");

        self.teardown_partial_connect().await?;

        log::info!("Disconnected: client_id={}", self.core.client_id);
        Ok(())
    }

    fn generate_order_status_report_task(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
        let client = self.report_client();
        let cached_oid = self.cached_report_oid(cmd);
        let command = cmd.clone();
        let dispatch_state = self.ws_dispatch_state.clone();
        let collection_state = dispatch_state.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let core = self.core.clone();
        let client_order_id = cmd.client_order_id;
        let queried_by_cloid = cmd.venue_order_id.is_none() && cached_oid.is_none();

        let recovery = client_order_id.and_then(|id| {
            let cache = core.cache();
            let order = cache.order(&id)?;
            let venue_order_id = cmd
                .venue_order_id
                .or_else(|| cache.venue_order_id(&id).copied());

            if order.account_id() != Some(core.account_id)
                || cmd
                    .instrument_id
                    .is_some_and(|id| id != order.instrument_id())
            {
                return None;
            }

            order_fill_recovery(&order, venue_order_id, &dispatch_state)
        });

        Some(ExecutionReportTask::new(
            async move {
                let client = client?;
                let (report, cancel_fills) = client
                    .collect_order_status_report(&command, cached_oid)
                    .await?;

                let fills = match (&report, recovery) {
                    (CollectedOrderReport::Oid(report), Some(recovery)) => {
                        let evidence = collect_query_order_fill_evidence(
                            &client.http_client,
                            &client.account_address,
                            report,
                            &recovery,
                            &collection_state,
                        )
                        .await;

                        match evidence {
                            OrderFillEvidence::Skipped => None,
                            OrderFillEvidence::BindingChanged => anyhow::bail!(
                                "order binding changed while recovering fills for {}",
                                recovery.context.identity.client_order_id
                            ),
                            OrderFillEvidence::Collected(fills) => Some(fills.context(
                                "matching venue fill commission cannot be represented as Money",
                            )?),
                        }
                    }
                    _ => None,
                };

                Ok((report, fills, cancel_fills))
            },
            move |(report, fills, cancel_fills)| {
                let mut report = finish_order_status_report(
                    report,
                    client_order_id,
                    &dispatch_state,
                    &emitter,
                    clock.get_time_ns(),
                )?;

                if let (Some(report), Some(fills), Some(recovery)) = (&report, fills, recovery) {
                    finish_order_fill_recovery(
                        &core,
                        &dispatch_state,
                        &emitter,
                        report,
                        &recovery,
                        fills,
                    )?;
                }

                if let Some(report) = &mut report {
                    let cache = core.cache();

                    if queried_by_cloid
                        && let Some(id) = client_order_id
                        && report.client_order_id == Some(id)
                        && let Some(order) = cache.order(&id)
                        && order.venue_order_id().is_none()
                        && order.account_id() == Some(report.account_id)
                        && order.instrument_id() == report.instrument_id
                    {
                        restore_reduce_only_cancel_qty(report, Some(order.quantity()));
                    }

                    set_reduce_only_snapshot_filled_qty(
                        &cache,
                        std::slice::from_mut(report),
                        &cancel_fills,
                    );
                }

                Ok(report)
            },
        ))
    }

    fn generate_order_status_reports_task(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
        let client = self.report_client();
        let command = cmd.clone();
        Some(ExecutionReportTask::new(
            async move { client?.collect_order_status_reports(&command).await },
            Ok,
        ))
    }

    fn generate_fill_reports_task(
        &self,
        cmd: &GenerateFillReports,
    ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
        let client = self.report_client();
        let core = self.core.clone();
        let cloid = self.cached_reduce_only_fill_cloid(cmd);
        let command = cmd.clone();
        Some(ExecutionReportTask::new(
            async move { client?.collect_fill_reports(command).await },
            move |reports| Ok(finish_fill_reports(&core, reports, cloid)),
        ))
    }

    fn generate_position_status_reports_task(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> Option<ExecutionReportTask<Vec<PositionStatusReport>>> {
        let client = self.report_client();
        let command = cmd.clone();
        Some(ExecutionReportTask::new(
            async move { client?.collect_position_status_reports(&command).await },
            Ok,
        ))
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let task = self
            .generate_order_status_report_task(cmd)
            .expect("Hyperliquid single-order report task");
        task.collection.await;
        (task.finish)()
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        self.report_client()?
            .collect_order_status_reports(cmd)
            .await
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        let cloid = self.cached_reduce_only_fill_cloid(&cmd);
        let reports = self.report_client()?.collect_fill_reports(cmd).await?;
        Ok(finish_fill_reports(&self.core, reports, cloid))
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        self.report_client()?
            .collect_position_status_reports(cmd)
            .await
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        let ts_init = self.clock.get_time_ns();
        let account_address = self.get_account_address()?;

        self.merge_pending_instruments_for_reports();

        // A terminal stream update removes an order's IDs while the reports are collected, and a
        // held child can be sent, so collect the orders again before matching
        let mut unindexed_orders = UnindexedOrders::new();
        self.collect_unindexed_orders(&mut unindexed_orders);

        let lookback_start = lookback_mins
            .map(DurationNanos::try_from_mins)
            .transpose()?
            .map(|lookback| ts_init.saturating_sub(lookback));

        // Fetch history before fills, so the fills cover every fill a history row implies
        let historical_orders = self
            .http_client
            .info_historical_orders_scoped(&account_address)
            .await
            .context("failed to fetch historical orders for mass status")?;
        let fills_response = self
            .http_client
            .info_user_fills_scoped(&account_address)
            .await
            .context("failed to fetch fills for mass status")?;
        let fills_capped = fills_response.is_capped();
        let dexes = self
            .http_client
            .reconciliation_dexes_from_activity(&historical_orders, &fills_response)
            .await
            .context("failed to determine reconciliation dexes")?;

        // The venue bounds both history endpoints to their most recent entries;
        // a saturated response may be truncated, so coverage is not provable
        let history_capped = historical_orders.is_capped() || fills_capped;
        let history_start = if history_capped {
            log::warn!(
                "Mass-status history response at venue cap ({HYPERLIQUID_RECENT_HISTORY_LIMIT}): \
                 marking reports incomplete"
            );
            fills_response
                .oldest_time_ms
                .and_then(|ms| ms.checked_mul(1_000_000))
                .map(UnixNanos::from)
        } else {
            None
        };

        let (mut order_reports, snapshot_positions) = self
            .request_mass_status_orders(&account_address, &dexes, history_capped)
            .await?;

        let position_sweep = match snapshot_positions {
            Some(positions) => {
                self.http_client
                    .request_snapshot_position_status_reports(&account_address, positions)
                    .await
            }
            None => {
                self.http_client
                    .request_position_status_reports_for_dexes(&account_address, None, &dexes)
                    .await
            }
        }
        .context("failed to generate position status reports")?;

        self.collect_unindexed_orders(&mut unindexed_orders);

        let fill_sweep = self
            .http_client
            .mass_status_fill_reports_from_response(
                &fills_response.rows,
                &historical_orders.rows,
                lookback_start,
                |fill, id| {
                    self.has_active_or_cached_order(fill, id, &order_reports, &unindexed_orders)
                },
            )
            .context("failed to generate fill reports")?;

        // Per-order fill totals from the whole fill history, before any lookback trim, and only
        // when that history is complete
        let mut fill_totals = (fill_sweep.complete && !fills_capped)
            .then(|| fill_totals_by_order(&fill_sweep.reports));

        let mut fill_reports = fill_sweep.reports;
        let position_reports = position_sweep.reports;
        let mut reports_complete =
            fill_sweep.complete && position_sweep.complete && !history_capped;
        let filled_limits = (!fill_reports.is_empty())
            .then(|| filled_limit_prices(&historical_orders.rows, &fill_reports, lookback_start));

        // Apply lookback filter to fills only (positions are current state,
        // and open orders must always be included for correct reconciliation)
        if let Some(start) = lookback_start {
            fill_reports.retain(|r| r.ts_event >= start);
        }

        let has_fills = !fill_reports.is_empty();
        let historical_sweep = self
            .http_client
            .mass_status_order_reports_from_response(historical_orders.rows, has_fills)
            .context("failed to generate historical order status reports")?;
        reports_complete &= historical_sweep.complete;

        let open_count = order_reports.len();

        if has_fills {
            let filled_order_ids: ahash::AHashSet<_> = fill_reports
                .iter()
                .filter(|report| !report.is_settlement)
                .map(|report| report.venue_order_id)
                .collect();
            let open_order_ids: ahash::AHashSet<_> = order_reports
                .iter()
                .map(|report| report.venue_order_id)
                .collect();
            let mut historical_reports = historical_sweep.reports;
            historical_reports.retain(|report| {
                filled_order_ids.contains(&report.venue_order_id)
                    && !open_order_ids.contains(&report.venue_order_id)
            });

            order_reports.extend(historical_reports);
        }

        set_reduce_only_snapshot_filled_qty(&self.core.cache(), &mut order_reports, &fill_reports);

        for report in &mut order_reports {
            report.client_order_id = resolve_report_cloid(
                &unindexed_orders,
                report.client_order_id,
                report.venue_order_id,
            );
        }

        for report in &mut fill_reports {
            report.client_order_id = resolve_report_cloid(
                &unindexed_orders,
                report.client_order_id,
                report.venue_order_id,
            );
        }

        let history = &mut order_reports[open_count..];

        if let Some(prices) = filled_limits {
            reports_complete &= restore_filled_limit_prices(
                &self.core.cache(),
                history,
                &mut fill_reports,
                &prices,
                fill_totals.as_mut(),
            );
        }

        if let Some(fill_totals) = &fill_totals {
            clamp_filled_reports_to_fills(history, fill_totals);
        }

        let mut mass_status = ExecutionMassStatus::new(
            self.core.client_id,
            self.core.account_id,
            self.core.venue,
            ts_init,
            None,
        );
        mass_status.set_report_window(lookback_start.or(history_start), reports_complete);
        mass_status.add_order_reports(order_reports);
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);

        log::info!(
            "Generated mass status: {} orders, {} fills, {} positions",
            mass_status.order_reports().len(),
            mass_status.fill_reports().len(),
            mass_status.position_reports().len(),
        );

        Ok(Some(mass_status))
    }
}

struct HyperliquidReportClient {
    http_client: HyperliquidHttpClient,
    account_address: String,
}

impl HyperliquidReportClient {
    async fn collect_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
        cached_oid: Option<u64>,
    ) -> anyhow::Result<(CollectedOrderReport, Vec<FillReport>)> {
        anyhow::ensure!(
            cmd.instrument_id
                .is_none_or(|id| self.http_client.allows_instrument(id)),
            "Instrument outside execution product scope"
        );

        let account_address = &self.account_address;

        if cmd.venue_order_id.is_none() && cmd.client_order_id.is_none() {
            log::warn!(
                "Cannot generate order status report without venue_order_id or client_order_id"
            );
            return Ok((CollectedOrderReport::NotFound, Vec::new()));
        }

        // Search open orders by cloid first when supplied. Hyperliquid modify
        // produces a new venue oid while preserving cloid, so a cached oid can
        // point at the canceled leg rather than the live replacement.
        let mut cloid_lookup_error = None;

        if let Some(client_order_id) = &cmd.client_order_id {
            match self
                .http_client
                .request_order_status_report_by_client_order_id(account_address, client_order_id)
                .await
            {
                Ok(Some(report)) => {
                    log::debug!("Generated order status report for {client_order_id}");
                    return Ok((CollectedOrderReport::Cloid(report), Vec::new()));
                }
                Ok(None) => {}
                Err(e) => {
                    log::warn!(
                        "Failed to generate order status report for {client_order_id}: {e}; \
                         falling back to oid lookup"
                    );
                    cloid_lookup_error = Some(anyhow::anyhow!(e));
                }
            }
        }

        let oid = match cmd.venue_order_id {
            Some(venue_order_id) => Some(
                venue_order_id
                    .as_str()
                    .parse::<u64>()
                    .context("failed to parse venue_order_id as oid")?,
            ),
            None => cached_oid,
        };

        let result = match (oid, &cmd.client_order_id) {
            (Some(oid), _) => {
                self.http_client
                    .request_order_status_lookup(account_address, oid)
                    .await
            }
            // An order closed before its acceptance arrived is only found by cloid
            (None, Some(client_order_id)) => {
                self.http_client
                    .request_order_status_report_by_cloid(account_address, client_order_id)
                    .await
            }
            (None, None) => Ok(None),
        };

        let lookup = result.context("failed to generate order status report")?;
        if lookup.is_none()
            && let Some(e) = cloid_lookup_error
        {
            return Err(e.context("cloid lookup failed and status lookup found no order"));
        }

        if let Some(mut lookup) = lookup {
            clamp_reduce_only_report_to_fills(
                &self.http_client,
                account_address,
                &mut lookup.report,
            )
            .await;
            let cancel_fills = collect_reduce_only_cancel_fills(
                &self.http_client,
                account_address,
                &lookup,
                cmd.client_order_id,
            )
            .await?;

            if let Some(client_order_id) = cmd.client_order_id {
                link_queried_report(
                    &self.http_client,
                    &mut lookup.report,
                    client_order_id,
                    false,
                );
            }

            log::debug!(
                "Generated order status report for oid {}",
                lookup.report.venue_order_id
            );
            return Ok((CollectedOrderReport::Oid(lookup.report), cancel_fills));
        } else if let Some(oid) = oid {
            log::debug!("No order status report found for oid {oid}");
        } else {
            log::debug!("No order status report found for {:?}", cmd.client_order_id);
        }

        Ok((CollectedOrderReport::NotFound, Vec::new()))
    }

    async fn collect_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let account_address = &self.account_address;

        let mut reports = self
            .http_client
            .request_order_status_reports(account_address, cmd.instrument_id)
            .await
            .context("failed to generate order status reports")?;

        retain_order_status_reports(&mut reports, cmd);

        log::debug!("Generated {} order status reports", reports.len());
        Ok(reports)
    }

    async fn collect_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        let account_address = &self.account_address;

        let mut reports = self
            .http_client
            .request_fill_reports(account_address, cmd.instrument_id)
            .await
            .context("failed to generate fill reports")?;

        reports.retain(|report| {
            cmd.venue_order_id
                .is_none_or(|id| !report.is_settlement && report.venue_order_id == id)
                && cmd.start.is_none_or(|start| report.ts_event >= start)
                && cmd.end.is_none_or(|end| report.ts_event <= end)
        });

        log::debug!("Generated {} fill reports", reports.len());
        Ok(reports)
    }

    async fn collect_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let account_address = &self.account_address;

        let reports = self
            .http_client
            .request_position_status_reports(account_address, cmd.instrument_id)
            .await
            .context("failed to generate position status reports")?;

        log::debug!("Generated {} position status reports", reports.len());
        Ok(reports)
    }
}

fn finish_fill_reports(
    core: &ExecutionClientCore,
    mut reports: Vec<FillReport>,
    cloid: Option<Cloid>,
) -> Vec<FillReport> {
    let cache = core.cache();

    // Unmapped fills must still match retained position fills after their order is purged
    reports.retain_mut(|report| {
        if report.is_settlement {
            return true;
        }

        if cloid.is_some_and(|cloid| {
            report
                .client_order_id
                .is_some_and(|id| Cloid::from_hex(id.as_str()).ok() != Some(cloid))
        }) {
            return false;
        }

        report.client_order_id = cache.client_order_id(&report.venue_order_id).copied();
        true
    });

    reports
}

enum CollectedOrderReport {
    Cloid(OrderStatusReport),
    Oid(OrderStatusReport),
    NotFound,
}

fn finish_order_status_report(
    collected: CollectedOrderReport,
    client_order_id: Option<ClientOrderId>,
    dispatch_state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<OrderStatusReport>> {
    let report = match &collected {
        CollectedOrderReport::Cloid(report) | CollectedOrderReport::Oid(report) => report,
        CollectedOrderReport::NotFound => return Ok(None),
    };

    if let Some(client_order_id) = client_order_id.or(report.client_order_id) {
        let current_oid = dispatch_state.cached_venue_order_id(&client_order_id);
        let older_leg = current_oid
            .is_some_and(|current_oid| venue_oid(report.venue_order_id) < venue_oid(current_oid));

        let superseded = match report.order_status {
            // Promoted legs still carry fill evidence; reconciliation suppresses their cancellation.
            OrderStatus::Canceled => {
                is_inflight_modify_old_leg_cancel(dispatch_state, &client_order_id, report)
            }
            OrderStatus::Accepted | OrderStatus::Triggered => older_leg,
            _ => false,
        };

        if superseded {
            log::debug!(
                "Suppressing {} for superseded leg on {client_order_id}",
                report.order_status
            );
            anyhow::bail!("order status report for superseded leg on {client_order_id}");
        }
    }

    Ok(match collected {
        CollectedOrderReport::Cloid(report) => {
            promote_replacement_from_query(&report, dispatch_state, emitter, ts_init);
            Some(report)
        }
        CollectedOrderReport::Oid(report) => Some(report),
        CollectedOrderReport::NotFound => None,
    })
}

fn finish_order_fill_recovery(
    core: &ExecutionClientCore,
    dispatch_state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    report: &OrderStatusReport,
    recovery: &OrderFillRecovery,
    fills: Vec<FillReport>,
) -> anyhow::Result<()> {
    let id = recovery.context.identity.client_order_id;
    let cache = core.cache();
    let order = cache
        .order(&id)
        .context("order disappeared during fill recovery")?;
    anyhow::ensure!(
        !order.is_closed()
            && !order.is_pending_update()
            && order.account_id() == Some(report.account_id)
            && order
                .venue_order_id()
                .is_none_or(|oid| oid == report.venue_order_id)
            && OrderContext::from(&*order) == recovery.context
            && query_order_recovery_is_current(dispatch_state, recovery, report),
        "order binding or terms changed while recovering fills for {id}"
    );

    if fills.is_empty() {
        return Ok(());
    }

    // A same-leg stream fill can overlap recovery, but an inferred fill uses a different trade ID
    let existing_fills_match = order.events_ref().iter().all(|event| match event {
        OrderEventAny::Filled(existing) => fills.iter().any(|fill| {
            existing.trade_id == fill.trade_id
                && existing.last_qty == fill.last_qty
                && existing.last_px == fill.last_px
                && existing.commission == Some(fill.commission)
        }),
        _ => true,
    });

    if !existing_fills_match {
        if order.events_ref().len() == recovery.event_count {
            return Ok(());
        }

        anyhow::bail!("cached fills differ from recovered fills for {id}");
    }

    let applied_trades = order.trade_ids();

    for fill in fills
        .into_iter()
        .filter(|fill| !applied_trades.contains(&&fill.trade_id))
    {
        emitter.try_send_execution_report(EngineExecutionReport::Fill(Box::new(fill)))?;
    }

    // The report consumer can reconcile before the queued fills reach the cache
    anyhow::bail!("waiting for recovered fills to apply for {id}");
}

// Mass status clamps a reduce-only `Filled` report to its fills from its own fill sweep. The
// single-order lookups have no fills, so fetch them under the same rules; a failed fetch, a
// history at the venue cap, or an incomplete history leaves the venue report as it is
async fn clamp_reduce_only_report_to_fills(
    http_client: &HyperliquidHttpClient,
    account_address: &str,
    report: &mut OrderStatusReport,
) {
    if report.order_status != OrderStatus::Filled || !report.reduce_only {
        return;
    }

    let venue_order_id = report.venue_order_id;
    let fills_response = match http_client.info_user_fills_scoped(account_address).await {
        Ok(fills) => fills,
        Err(e) => {
            log::warn!(
                "Failed to fetch fills for reduce-only order {venue_order_id}, keeping venue quantity: {e}"
            );
            return;
        }
    };

    if fills_response.is_capped() {
        log::debug!(
            "Fill history at venue cap, keeping venue quantity for reduce-only order {venue_order_id}"
        );
        return;
    }

    match http_client.fill_reports_from_response(fills_response.rows, Some(report.instrument_id)) {
        Ok(fill_sweep) if fill_sweep.complete => {
            let fill_totals = fill_totals_by_order(&fill_sweep.reports);
            clamp_filled_reports_to_fills(std::slice::from_mut(report), &fill_totals);
        }
        Ok(_) => log::debug!(
            "Fill history incomplete, keeping venue quantity for reduce-only order {venue_order_id}"
        ),
        Err(e) => log::warn!(
            "Failed to parse fills for reduce-only order {venue_order_id}, keeping venue quantity: {e}"
        ),
    }
}

fn fill_totals_by_order(fills: &[FillReport]) -> AHashMap<(InstrumentId, VenueOrderId), Decimal> {
    let mut totals: AHashMap<(InstrumentId, VenueOrderId), Decimal> = AHashMap::new();

    for fill in fills {
        if fill.is_settlement {
            continue;
        }

        *totals
            .entry((fill.instrument_id, fill.venue_order_id))
            .or_default() += fill.last_qty.as_decimal();
    }
    totals
}

async fn collect_reduce_only_cancel_fills(
    http_client: &HyperliquidHttpClient,
    account_address: &str,
    lookup: &OrderStatusLookup,
    client_order_id: Option<ClientOrderId>,
) -> anyhow::Result<Vec<FillReport>> {
    if !lookup.needs_cancel_fills {
        return Ok(Vec::new());
    }

    let report = &lookup.report;
    let cloid = lookup
        .cloid
        .or_else(|| client_order_id.and_then(|id| http_client.cached_client_order_id_cloid(&id)));
    let result = tokio::time::timeout(
        CANCEL_FILL_LOOKUP_TIMEOUT,
        http_client.request_cancel_fill_reports(account_address, report, cloid),
    )
    .await;

    match result {
        Ok(Ok(fills)) => Ok(fills),
        Ok(Err(e)) if e.is::<FillCommissionError>() => Err(e),
        Ok(Err(e)) => {
            log::warn!(
                "Failed to recover fills for canceled reduce-only order {}: {e}",
                report.venue_order_id
            );
            Ok(Vec::new())
        }
        Err(_) => {
            log::warn!(
                "Timed out reading fills for canceled reduce-only order {}",
                report.venue_order_id
            );
            Ok(Vec::new())
        }
    }
}

fn filled_limit_prices(
    history: &[HyperliquidOrderStatusEntry],
    fills: &[FillReport],
    start: Option<UnixNanos>,
) -> AHashMap<u64, Option<(Decimal, Decimal)>> {
    let mut prices = AHashMap::new();

    for entry in history {
        if OrderStatus::from(entry.status) != OrderStatus::Filled {
            continue;
        }

        let order = &entry.order;
        let price = (order.order_type.as_deref() == Some("Limit"))
            .then(|| (order.limit_px, order.orig_sz.abs() - order.sz.abs()));
        prices
            .entry(order.oid)
            .and_modify(|px| *px = None)
            .or_insert(price);
    }

    if let Some(start) = start {
        for fill in fills
            .iter()
            .filter(|fill| !fill.is_settlement && fill.ts_event < start)
        {
            prices.remove(&venue_oid(fill.venue_order_id));
        }
    }

    prices
}

fn restore_filled_limit_prices(
    cache: &Cache,
    reports: &mut [OrderStatusReport],
    fills: &mut Vec<FillReport>,
    prices: &AHashMap<u64, Option<(Decimal, Decimal)>>,
    mut fill_totals: Option<&mut AHashMap<(InstrumentId, VenueOrderId), Decimal>>,
) -> bool {
    let mut missing = AHashMap::new();

    for report in reports {
        if !matches!(
            report.order_status,
            OrderStatus::Filled | OrderStatus::Canceled
        ) || report.order_type != OrderType::Limit
            || report.price.is_some()
            || cache.client_order_id(&report.venue_order_id).is_some()
        {
            continue;
        }

        let Some(&Some(price)) = prices.get(&venue_oid(report.venue_order_id)) else {
            continue;
        };

        missing.insert(report.venue_order_id, (report, price, Vec::new()));
    }

    if missing.is_empty() {
        return true;
    }

    for fill in fills.iter().filter(|fill| !fill.is_settlement) {
        if let Some((_, _, group)) = missing.get_mut(&fill.venue_order_id) {
            group.push(fill);
        }
    }

    let mut complete = true;
    let mut duplicates = AHashSet::new();

    for (oid, (report, (limit_px, size_delta), fills)) in missing {
        let full_qty = fill_totals
            .as_mut()
            .and_then(|totals| totals.get_mut(&(report.instrument_id, oid)));

        match filled_limit_price(cache, report, &fills, limit_px, size_delta, full_qty) {
            Ok(Some((price, repeated))) => {
                report.price = Some(price);
                duplicates.extend(repeated);
            }
            Ok(None) => {}
            Err(e) => {
                log::warn!("Invalid limit price for order {oid}: {e}");
                complete = false;
            }
        }
    }

    if !duplicates.is_empty() {
        fills.retain(|fill| !duplicates.contains(&fill.report_id));
    }

    complete
}

fn filled_limit_price(
    cache: &Cache,
    report: &OrderStatusReport,
    fills: &[&FillReport],
    limit_px: Decimal,
    size_delta: Decimal,
    full_qty: Option<&mut Decimal>,
) -> anyhow::Result<Option<(Price, Vec<UUID4>)>> {
    // A standalone snapshot without its execution client can infer a missing trade at the limit
    let mut seen: AHashMap<_, &FillReport> = AHashMap::new();
    let mut total = Decimal::ZERO;
    let mut retained = Decimal::ZERO;
    let mut duplicates = Vec::new();
    let mut client_order_id = report.client_order_id;

    for fill in fills {
        if fill.instrument_id != report.instrument_id
            || Some(fill.order_side) != report.order_side
            || fill.last_qty.is_zero()
            || !fill.last_px.is_positive()
            || fill
                .client_order_id
                .zip(client_order_id)
                .is_some_and(|(id, known)| !same_cloid(id, known))
        {
            return Ok(None);
        }

        client_order_id = client_order_id.or(fill.client_order_id);
        retained += fill.last_qty.as_decimal();

        if let Some(previous) = seen.get(&fill.trade_id) {
            if !same_fill_report(previous, fill) {
                return Ok(None);
            }

            duplicates.push(fill.report_id);
            continue;
        }

        seen.insert(fill.trade_id, *fill);
        total += fill.last_qty.as_decimal();
    }

    let can_clamp = report.reduce_only
        && report.order_status == OrderStatus::Filled
        && full_qty.as_deref() == Some(&retained);

    if fills.is_empty()
        || total > size_delta
        || (total < size_delta && !can_clamp)
        || client_order_id.is_some_and(|id| cache.order_exists(&id))
    {
        return Ok(None);
    }

    let price = Price::from_decimal_dp(limit_px, fills[0].last_px.precision)?;
    anyhow::ensure!(
        price.is_positive() && price.as_decimal() == limit_px,
        "invalid limitPx {limit_px}"
    );

    // The reduce-only clamp must count the same trades as position reconciliation
    if let Some(qty) = full_qty {
        *qty -= retained - total;
    }

    Ok(Some((price, duplicates)))
}

fn same_cloid(id: ClientOrderId, known: ClientOrderId) -> bool {
    id == known
        || Cloid::from_hex(id.as_str())
            .is_ok_and(|value| Cloid::from_hex(known.as_str()) == Ok(value))
}

fn same_fill_report(previous: &FillReport, fill: &FillReport) -> bool {
    // Both callers validate any supplied client order ID before comparing repeated trades
    let comparable = FillReport {
        client_order_id: previous.client_order_id,
        report_id: previous.report_id,
        ts_init: previous.ts_init,
        ..fill.clone()
    };

    comparable == *previous
}

fn set_reduce_only_snapshot_filled_qty(
    cache: &Cache,
    reports: &mut [OrderStatusReport],
    fills: &[FillReport],
) {
    let mut reports = reports
        .iter_mut()
        .filter(|r| r.reduce_only && r.order_status != OrderStatus::Filled)
        .peekable();

    if reports.peek().is_none() {
        return;
    }

    let mut fills_by_order: AHashMap<_, Vec<_>> = AHashMap::new();
    for fill in fills.iter().filter(|fill| !fill.is_settlement) {
        fills_by_order
            .entry((fill.account_id, fill.instrument_id, fill.venue_order_id))
            .or_default()
            .push(fill);
    }

    for report in reports {
        let order = cache
            .client_order_id(&report.venue_order_id)
            .and_then(|id| cache.order(id))
            .filter(|order| {
                order.venue_order_id() == Some(report.venue_order_id)
                    && order.account_id() == Some(report.account_id)
                    && order.instrument_id() == report.instrument_id
            });

        restore_reduce_only_cancel_qty(report, order.as_ref().map(|order| order.quantity()));

        // The history window can omit already applied trades. A snapshot below the
        // projected total would tell reconciliation to void them.
        let mut seen: AHashSet<_> = order
            .iter()
            .flat_map(|order| order.trade_ids())
            .copied()
            .collect();
        let additional: Decimal = fills_by_order
            .get(&(
                report.account_id,
                report.instrument_id,
                report.venue_order_id,
            ))
            .into_iter()
            .flatten()
            .filter(|fill| Some(fill.order_side) == report.order_side && seen.insert(fill.trade_id))
            .map(|fill| fill.last_qty.as_decimal())
            .sum();
        let total =
            order.map_or(Decimal::ZERO, |order| order.filled_qty().as_decimal()) + additional;

        if let Ok(quantity) = Quantity::from_decimal_dp(total, report.filled_qty.precision) {
            report.filled_qty = quantity;
        }
    }
}

fn restore_reduce_only_cancel_qty(report: &mut OrderStatusReport, quantity: Option<Quantity>) {
    if report.reduce_only
        && report.order_status == OrderStatus::Canceled
        && report.quantity.is_zero()
        && let Some(quantity) = quantity
    {
        report.quantity = quantity;
    }
}

// The venue reports a reduce-only order `filled` with nothing remaining once it closes the
// position, even when the position was smaller than the order, so the row's filled quantity
// exceeds the order's fills and the core would try to infer the missing fill. Clamp such a
// `Filled` report to its fills. Other orders are left alone and logged, since a shortfall there
// is not a known venue shape.
fn clamp_filled_reports_to_fills(
    reports: &mut [OrderStatusReport],
    fill_totals: &AHashMap<(InstrumentId, VenueOrderId), Decimal>,
) {
    for report in reports {
        if report.order_status != OrderStatus::Filled {
            continue;
        }

        let Some(&fill_total) = fill_totals.get(&(report.instrument_id, report.venue_order_id))
        else {
            continue;
        };

        if fill_total.is_zero() || fill_total >= report.filled_qty.as_decimal() {
            continue;
        }

        if !report.reduce_only {
            log::warn!(
                "Filled order {} reports {} filled but its fills total {fill_total}, leaving as is",
                report.venue_order_id,
                report.filled_qty,
            );
            continue;
        }

        let Ok(filled_qty) = Quantity::from_decimal_dp(fill_total, report.filled_qty.precision)
        else {
            log::warn!(
                "Cannot clamp filled order {} to its fill total {fill_total}",
                report.venue_order_id,
            );
            continue;
        };

        log::info!(
            "Clamping reduce-only order {} to its fills: venue quantity {}, filled {filled_qty}",
            report.venue_order_id,
            report.quantity,
        );
        report.quantity = filled_qty;
        report.filled_qty = filled_qty;
    }
}

impl HyperliquidExecutionClient {
    async fn start_ws_stream(&self) -> anyhow::Result<()> {
        // Must match REST queries; mismatch silently drops fills on agent wallets
        let subscription_address = self.get_account_address()?;

        let mut ws_client = self.ws_client.clone();

        let ts_start = self.clock.get_time_ns();
        ws_client.connect().await?;
        if let Err(e) = ws_client
            .subscribe_order_updates(&subscription_address)
            .await
        {
            let _ = ws_client.disconnect().await;
            return Err(e);
        }

        if let Err(e) = ws_client.subscribe_user_events(&subscription_address).await {
            let _ = ws_client.disconnect().await;
            return Err(e);
        }

        let (mut perp_state, mut spot_state, abstraction) = self.refresh_account_state().await?;
        ws_client
            .subscribe_account_state(
                &subscription_address,
                abstraction == HyperliquidAccountAbstraction::PortfolioMargin,
            )
            .await?;
        log::debug!("Subscribed to Hyperliquid execution updates for {subscription_address}");

        let emitter = self.emitter.clone();
        let dispatch_state = self.ws_dispatch_state.clone();
        let staged_brackets = self.staged_brackets.clone();
        let http_client = self.http_client.clone();
        let builder = self.http_client.builder_attribution();
        let clock = self.clock;
        let session_spawner = self
            .session_tasks
            .spawner()
            .map_err(|e| anyhow::anyhow!("Hyperliquid session task admission is closed: {e}"))?;

        self.session_tasks.spawn(async move {
            // Cloids for external / untracked orders that reach a terminal
            // state: we evict their mapping immediately so long-running
            // sessions do not leak. Tracked orders clear their own cloid
            // mapping from the dispatch `cleanup_terminal` path below.
            //
            // For a tracked order that hits a status-only `FILLED` marker
            // without an accompanying fill, we defer the cloid cleanup until
            // the matching `FillReport` arrives so partial fills do not lose
            // their `client_order_id` link. The bounded FIFO cache keeps
            // orphaned entries from growing unbounded.
            let mut pending_filled_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

            // Venue time of the latest delivered report (the stream start before any), so a
            // stalled stream cannot push the recovery window past events lost after it.
            let mut ts_last_report = ts_start;
            let mut recovery_window = dispatch_state
                .has_pending_cancels()
                .then_some(RecoveryWindow { ts_start, epoch: 0 });
            let mut cancel_fallback = CancelFallback {
                recovered_epoch: recovery_window.is_none().then_some(0),
                ..CancelFallback::default()
            };
            let mut initial_recovery = InitialRecovery::default();
            let (follow_up_tx, mut follow_up_rx) =
                tokio::sync::mpsc::unbounded_channel::<RecoveryHistory>();

            if let Some(window) = recovery_window {
                spawn_follow_up_history_read(
                    &http_client,
                    &dispatch_state,
                    &subscription_address,
                    window,
                    follow_up_tx.clone(),
                    &session_spawner,
                );
            }

            loop {
                let event = next_execution_event(
                    &mut recovery_window,
                    &mut initial_recovery,
                    &mut cancel_fallback,
                    &mut follow_up_rx,
                    &mut ws_client,
                    &http_client,
                    &dispatch_state,
                )
                .await;

                match event {
                    Some((msg, reconnect_epoch)) => match msg {
                        NautilusWsMessage::ExecutionReports(reports) => {
                            for report in reports {
                                process_stream_execution_report(
                                    report,
                                    &dispatch_state,
                                    &emitter,
                                    &ws_client,
                                    &http_client,
                                    &staged_brackets,
                                    &builder,
                                    clock,
                                    &session_spawner,
                                    &mut pending_filled_cloids,
                                    &mut ts_last_report,
                                );
                            }
                        }
                        NautilusWsMessage::ClearinghouseState(state) => {
                            emit_account_state(
                                &emitter,
                                &state,
                                &spot_state,
                                abstraction,
                                clock.get_time_ns(),
                            )
                            .inspect(|()| perp_state = state)
                            .unwrap_or_else(|e| {
                                log::error!("Failed to update account state: {e:#}");
                            });
                        }
                        NautilusWsMessage::SpotState(state) => {
                            emit_account_state(
                                &emitter,
                                &perp_state,
                                &state,
                                abstraction,
                                clock.get_time_ns(),
                            )
                            .inspect(|()| spot_state = state)
                            .unwrap_or_else(|e| {
                                log::error!("Failed to update account state: {e:#}");
                            });
                        }
                        NautilusWsMessage::Reconnected => {
                            log::info!("WebSocket reconnected");

                            let Some(epoch) = reconnect_epoch else {
                                log::warn!(
                                    "Ignoring reconnect notification without a transport epoch"
                                );
                                continue;
                            };

                            let ts_start =
                                recovery_window.map_or(ts_last_report, |window| window.ts_start);
                            let window = RecoveryWindow { ts_start, epoch };

                            recovery_window = Some(window);
                            cancel_fallback = CancelFallback::default();

                            let read = read_reconnect_history(
                                ws_client.clone(),
                                http_client.clone(),
                                Arc::clone(&dispatch_state),
                                subscription_address.clone(),
                                window,
                                follow_up_tx.clone(),
                                session_spawner.clone(),
                            );
                            initial_recovery.start(
                                Box::pin(read),
                                &dispatch_state,
                                &staged_brackets.lock(),
                            );
                        }
                        NautilusWsMessage::Error(e) => {
                            log::warn!("WebSocket error: {e}");
                        }
                        NautilusWsMessage::Trades(_)
                        | NautilusWsMessage::Quote(_)
                        | NautilusWsMessage::Deltas(_)
                        | NautilusWsMessage::CompactBook { .. }
                        | NautilusWsMessage::Depth(_)
                        | NautilusWsMessage::BookInvalid { .. }
                        | NautilusWsMessage::Candle(_)
                        | NautilusWsMessage::MarkPrice(_)
                        | NautilusWsMessage::IndexPrice(_)
                        | NautilusWsMessage::FundingRate(_)
                        | NautilusWsMessage::CustomData(_) => {}
                    },
                    None => {
                        log::debug!("WebSocket next_event returned None, stream closed");
                        break;
                    }
                }
            }
        })?;

        log::debug!("Hyperliquid WebSocket execution stream started");
        Ok(())
    }
}

#[expect(clippy::too_many_arguments)]
fn process_stream_execution_report(
    mut report: ExecutionReport,
    dispatch_state: &Arc<WsDispatchState>,
    emitter: &ExecutionEventEmitter,
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    staged_brackets: &Arc<Mutex<StagedBracketState>>,
    builder: &Option<crate::http::models::HyperliquidExchangeBuilderFee>,
    clock: &'static AtomicTime,
    session_spawner: &TaskSpawner,
    pending_filled_cloids: &mut FifoCache<ClientOrderId, 10_000>,
    ts_last_report: &mut UnixNanos,
) {
    let instrument_id = match &report {
        ExecutionReport::Fill(report) => report.instrument_id,
        ExecutionReport::Order(report) => report.instrument_id,
    };

    if !http_client.allows_instrument(instrument_id) {
        return;
    }

    *ts_last_report = (*ts_last_report).max(ts_venue(&report));

    let trigger_causation_id = match &report {
        ExecutionReport::Order(report) if report.order_status == OrderStatus::Filled => None,
        ExecutionReport::Order(report) => Some(report.report_id),
        ExecutionReport::Fill(report) => Some(report.report_id),
    };

    let staged_parent_fill = resolve_fill_client_order_id(&mut report, dispatch_state);
    let staged_parent_terminal = staged_parent_terminal(&report, dispatch_state);
    let active_child_terminal = active_child_terminal(&report, dispatch_state);
    let active_child_fill = active_child_fill(&report, dispatch_state);

    let (terminal_skipped, corrective) = handle_execution_report(
        report,
        dispatch_state,
        emitter,
        ws_client,
        http_client,
        pending_filled_cloids,
        clock.get_time_ns(),
    );

    if let Some((cid, corrective)) = corrective {
        spawn_corrective_reduce(
            ws_client,
            http_client,
            dispatch_state,
            cid,
            corrective,
            session_spawner,
        );
    }

    handle_staged_parent_report(
        staged_parent_fill,
        staged_parent_terminal.filter(|_| !terminal_skipped),
        trigger_causation_id,
        emitter,
        ws_client,
        http_client,
        dispatch_state,
        staged_brackets,
        builder,
        clock,
        session_spawner,
    );

    handle_active_child_report(
        active_child_fill,
        active_child_terminal,
        terminal_skipped,
        trigger_causation_id,
        emitter,
        ws_client,
        http_client,
        dispatch_state,
        staged_brackets,
        session_spawner,
    );
}

fn resolve_fill_client_order_id(
    report: &mut ExecutionReport,
    dispatch_state: &WsDispatchState,
) -> Option<ClientOrderId> {
    match report {
        ExecutionReport::Fill(report) => {
            report.client_order_id = report
                .client_order_id
                .or_else(|| dispatch_state.pending_cancel_client_order_id(report.venue_order_id));
            report.client_order_id
        }
        ExecutionReport::Order(_) => None,
    }
}

fn active_child_terminal(
    report: &ExecutionReport,
    dispatch_state: &WsDispatchState,
) -> Option<ClientOrderId> {
    match report {
        ExecutionReport::Order(report)
            if matches!(
                report.order_status,
                OrderStatus::Filled
                    | OrderStatus::Canceled
                    | OrderStatus::Rejected
                    | OrderStatus::Expired
            ) =>
        {
            report.client_order_id
        }
        ExecutionReport::Fill(report) => report.client_order_id.filter(|client_order_id| {
            let Some(context) = dispatch_state.lookup_context(client_order_id) else {
                return false;
            };

            let previous = dispatch_state
                .previous_filled_qty(client_order_id)
                .unwrap_or_else(|| Quantity::zero(report.last_qty.precision));
            previous + report.last_qty >= context.quantity
        }),
        _ => None,
    }
}

fn active_child_fill(
    report: &ExecutionReport,
    dispatch_state: &WsDispatchState,
) -> Option<(ClientOrderId, Quantity, Quantity)> {
    match report {
        ExecutionReport::Fill(report) => report.client_order_id.and_then(|client_order_id| {
            dispatch_state
                .lookup_context(&client_order_id)
                .map(|context| {
                    (
                        client_order_id,
                        dispatch_state
                            .previous_filled_qty(&client_order_id)
                            .unwrap_or_else(|| Quantity::zero(report.last_qty.precision)),
                        context.quantity,
                    )
                })
        }),
        ExecutionReport::Order(_) => None,
    }
}

#[expect(clippy::too_many_arguments)]
fn handle_staged_parent_report(
    staged_parent_fill: Option<ClientOrderId>,
    staged_parent_terminal: Option<(ClientOrderId, UnixNanos, bool)>,
    causation_id: Option<UUID4>,
    emitter: &ExecutionEventEmitter,
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    dispatch_state: &Arc<WsDispatchState>,
    staged_brackets: &Arc<Mutex<StagedBracketState>>,
    builder: &Option<crate::http::models::HyperliquidExchangeBuilderFee>,
    clock: &'static AtomicTime,
    session_spawner: &TaskSpawner,
) {
    let staged_parent_fill = staged_parent_fill
        .or(staged_parent_terminal
            .and_then(|(parent_id, _, has_fill)| has_fill.then_some(parent_id)));

    if let Some(parent_id) = staged_parent_fill
        && let Some(children) =
            release_staged_children(&parent_id, staged_brackets, emitter, causation_id)
    {
        spawn_staged_children(
            children,
            emitter,
            ws_client,
            http_client,
            dispatch_state.clone(),
            staged_brackets.clone(),
            builder.clone(),
            clock,
            session_spawner,
            causation_id,
        );
    }

    if let Some((parent_id, ts_event, false)) = staged_parent_terminal {
        let children = staged_brackets.lock().cancel_for_parent(&parent_id);
        for child in children {
            emitter.emit_order_canceled(&child, None, ts_event, causation_id);
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn handle_active_child_report(
    active_child_fill: Option<(ClientOrderId, Quantity, Quantity)>,
    active_child_terminal: Option<ClientOrderId>,
    terminal_skipped: bool,
    causation_id: Option<UUID4>,
    emitter: &ExecutionEventEmitter,
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    dispatch_state: &Arc<WsDispatchState>,
    staged_brackets: &Mutex<StagedBracketState>,
    session_spawner: &TaskSpawner,
) {
    if let Some((client_order_id, previous, quantity)) = active_child_fill
        && let Some(cumulative) = dispatch_state.previous_filled_qty(&client_order_id)
        && cumulative > previous
        && cumulative < quantity
    {
        let sibling = staged_brackets.lock().active_sibling(&client_order_id);
        if let Some(sibling) = sibling {
            spawn_active_sibling_resize(
                sibling,
                quantity - cumulative,
                emitter,
                ws_client,
                http_client,
                dispatch_state,
                session_spawner,
            );
        }
    }

    if let Some(client_order_id) = active_child_terminal.filter(|_| !terminal_skipped) {
        let (staged_sibling, sibling) = {
            let mut state = staged_brackets.lock();

            (
                state.take_staged_sibling(&client_order_id),
                state.take_active_sibling(&client_order_id),
            )
        };

        if let Some(order) = staged_sibling {
            let ts_event = get_atomic_clock_realtime().get_time_ns();
            emitter.emit_order_canceled(&order, None, ts_event, causation_id);
        }

        if let Some(sibling) = sibling {
            spawn_active_sibling_cancel(
                sibling,
                emitter,
                ws_client,
                http_client,
                dispatch_state,
                session_spawner,
            );
        }
    }
}

fn emit_account_state(
    emitter: &ExecutionEventEmitter,
    perp_state: &ClearinghouseState,
    spot_state: &SpotClearinghouseState,
    abstraction: HyperliquidAccountAbstraction,
    ts_event: UnixNanos,
) -> anyhow::Result<()> {
    let (balances, margins) =
        parse_combined_account_balances_and_margins(perp_state, spot_state, abstraction)
            .context("failed to parse combined account balances and margins")?;
    let info = account_state_info(abstraction);
    emitter.emit_account_state(balances, margins, true, ts_event, info);
    Ok(())
}

async fn run_scheduled_cancel_refresh<F>(
    refresh_interval: Duration,
    cancellation: &CancellationToken,
    ws_client: &HyperliquidWebSocketClient,
    mut refresh: impl FnMut() -> F,
) where
    F: Future<Output = anyhow::Result<()>>,
{
    let mut interval = tokio::time::interval_at(
        tokio::time::Instant::now() + refresh_interval,
        refresh_interval,
    );
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => break,
            _ = interval.tick() => {}
        }

        if !ws_client.is_active() {
            continue;
        }

        tokio::select! {
            biased;
            () = cancellation.cancelled() => break,
            result = refresh() => {
                if let Err(e) = result {
                    log::error!("Scheduled cancellation refresh failed; the last deadline may expire: {e:#}");
                }
            }
        }
    }
}

async fn refresh_scheduled_cancel(
    http_client: &HyperliquidHttpClient,
    clock: &AtomicTime,
    timeout: Duration,
    refresh_interval: Duration,
) -> anyhow::Result<()> {
    let timeout_ms = u64::try_from(timeout.as_millis())?;
    let deadline = clock
        .get_time_ms()
        .checked_add(timeout_ms)
        .context("scheduled cancellation deadline overflows milliseconds")?;

    tokio::time::timeout(
        refresh_interval,
        http_client.schedule_cancel(Some(deadline)),
    )
    .await
    .context("scheduled cancellation request timed out")??;
    Ok(())
}

#[derive(Default)]
struct CancelFallback {
    recovered_epoch: Option<u64>,
    queued_at_deadline: Option<(tokio::time::Instant, usize)>,
}

impl CancelFallback {
    fn cancel_cutoff(&mut self, queue_len: impl FnOnce() -> usize) -> Option<tokio::time::Instant> {
        let (cutoff, remaining) = self
            .queued_at_deadline
            .get_or_insert_with(|| (tokio::time::Instant::now(), queue_len()));

        if *remaining == 0 {
            let cutoff = *cutoff;
            self.queued_at_deadline = None;
            return Some(cutoff);
        }

        *remaining -= 1;
        None
    }
}

// The initial history read can bind legs that changed during the gap, so stream reports for
// orders open at the reconnect wait for it in arrival order, except a fill on the bound leg with
// no modify or cancel pending, which history cannot rebind or close.
#[derive(Default)]
struct InitialRecovery {
    // Polled by the stream loop, so a reconnect still recovers after task admission closes
    read: Option<BoxFuture<'static, RecoveryHistory>>,
    // What arrived behind the read, in order. Each step takes its turn in the stream loop as if it
    // had just arrived, so released cancels and finished follow-ups go ahead of it.
    queue: VecDeque<RecoveryStep>,
    orders: AHashSet<ClientOrderId>,
    held_orders: AHashSet<ClientOrderId>,
    // Legs with a report waiting, since a later one can lack the CLOID or resolve differently
    held_legs: AHashSet<VenueOrderId>,
}

enum RecoveryStep {
    Read(BoxFuture<'static, RecoveryHistory>),
    Held(Vec<ExecutionReport>),
}

impl InitialRecovery {
    fn start(
        &mut self,
        read: BoxFuture<'static, RecoveryHistory>,
        dispatch_state: &WsDispatchState,
        staged_brackets: &StagedBracketState,
    ) {
        if self.read.is_none() {
            self.read = Some(read);
        } else {
            self.queue.push_back(RecoveryStep::Read(read));
        }

        for entry in &dispatch_state.order_contexts {
            let id = *entry.key();
            self.orders.insert(id);

            // History can trigger these or activate and resize a bracket leg, so all their
            // reports wait for it.
            if !matches!(
                entry.identity.order_type,
                OrderType::Limit | OrderType::Market
            ) || staged_brackets.is_leg(&id)
            {
                self.held_orders.insert(id);
            }
        }
    }

    fn hold(&mut self, reports: &mut Vec<ExecutionReport>, dispatch_state: &WsDispatchState) {
        if self.orders.is_empty() {
            return;
        }

        let (held, live): (Vec<_>, Vec<_>) =
            std::mem::take(reports).into_iter().partition(|report| {
                let (client_order_id, leg, is_fill) = match report {
                    ExecutionReport::Order(order) => {
                        (order.client_order_id, order.venue_order_id, false)
                    }
                    ExecutionReport::Fill(fill) => {
                        let leg = fill.venue_order_id;
                        let client_order_id = fill
                            .client_order_id
                            .or_else(|| dispatch_state.pending_cancel_client_order_id(leg));
                        (client_order_id, leg, true)
                    }
                };
                let waits = self.held_legs.contains(&leg)
                    || match client_order_id {
                        Some(id) if self.orders.contains(&id) => {
                            !is_fill
                                || self.held_orders.contains(&id)
                                || dispatch_state.cached_venue_order_id(&id) != Some(leg)
                                || dispatch_state.has_pending_modify(&id)
                                || dispatch_state.pending_cancel_client_order_id(leg).is_some()
                        }
                        Some(_) => false,
                        // Only a cancel still in history or held here can identify the fill
                        None => is_fill,
                    };

                if waits {
                    self.held_legs.insert(leg);
                    self.held_orders.extend(client_order_id);
                }
                waits
            });

        if !held.is_empty() {
            self.queue.push_back(RecoveryStep::Held(held));
        }
        *reports = live;
    }

    fn finish_read(&mut self) {
        self.read = None;

        if !self
            .queue
            .iter()
            .any(|step| matches!(step, RecoveryStep::Read(_)))
        {
            self.orders.clear();
            self.held_orders.clear();
            self.held_legs.clear();
        }
    }

    fn next_step(&mut self) -> Vec<ExecutionReport> {
        match self.queue.pop_front() {
            Some(RecoveryStep::Held(reports)) => reports,
            Some(RecoveryStep::Read(read)) => {
                self.read = Some(read);
                Vec::new()
            }
            None => Vec::new(),
        }
    }
}

async fn next_execution_event(
    recovery_window: &mut Option<RecoveryWindow>,
    initial_recovery: &mut InitialRecovery,
    fallback: &mut CancelFallback,
    follow_up_rx: &mut tokio::sync::mpsc::UnboundedReceiver<RecoveryHistory>,
    ws_client: &mut HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    dispatch_state: &WsDispatchState,
) -> Option<(NautilusWsMessage, Option<u64>)> {
    // Released and overdue terminal reports take the same path, so bracket siblings react to them.
    // History is built here, against the dispatch state it replays into
    let can_release_overdue = fallback
        .recovered_epoch
        .is_some_and(|epoch| ws_client.active_connection_epoch() == Some(epoch));

    if !can_release_overdue {
        fallback.queued_at_deadline = None;
    }

    let reading = initial_recovery.read.is_some();
    let mut from_history = false;
    let mut from_stream = false;
    let mut event = tokio::select! {
        biased;
        // Cancels history could change stay queued on the client, so a disconnect cannot drop them
        released = dispatch_state
            .recv_released_cancels(|id| !(reading && initial_recovery.orders.contains(id))) => {
            let reports = released.into_iter().map(ExecutionReport::Order).collect();
            Some((NautilusWsMessage::ExecutionReports(reports), None))
        }
        Some((history, window)) = async {
            match &mut initial_recovery.read {
                Some(read) => Some(read.await),
                None => follow_up_rx.recv().await,
            }
        } => {
            from_history = true;

            if reading {
                initial_recovery.finish_read();
            }

            let history_complete = matches!(&history, Ok((Ok(_), _)));
            let reports = history.and_then(|(orders, mut fills)| {
                let orders = orders.unwrap_or_else(|e| {
                    log::warn!("Recovering parked fills without order history: {e:#}");
                    fills.retain(|fill| {
                        dispatch_state
                            .pending_cancel_client_order_id(VenueOrderId::new(fill.oid.to_string()))
                            .is_some()
                    });
                    Vec::new()
                });
                reconnect_reports_from_history(
                    fills,
                    orders,
                    window.ts_start.saturating_sub(RECONNECT_RECOVERY_MARGIN),
                    ws_client,
                    http_client,
                    dispatch_state,
                )
            })
            .inspect(|reports| {
                log::info!(
                    "Recovered {} execution reports in the {} history read",
                    reports.len(),
                    if reading { "initial" } else { "follow-up" },
                );
            })
            .inspect_err(|e| {
                log::error!(
                    "Failed the {} history read: {e:#}",
                    if reading { "initial" } else { "follow-up" },
                );
            });

            // An older read cannot settle a gap reopened by a newer reconnect
            if !reading && *recovery_window == Some(window) {
                fallback.recovered_epoch = Some(window.epoch);
                if history_complete && reports.is_ok() {
                    *recovery_window = None;
                }
            }

            let reports = reports.unwrap_or_default();
            Some((NautilusWsMessage::ExecutionReports(reports), None))
        }
        () = std::future::ready(()), if !reading && !initial_recovery.queue.is_empty() => {
            Some((NautilusWsMessage::ExecutionReports(initial_recovery.next_step()), None))
        }
        () = async {
            if fallback.queued_at_deadline.is_none() {
                dispatch_state.wait_overdue_cancel().await;
            }
        }, if can_release_overdue => {
            // Give fills already queued at the deadline priority even if receive would yield
            if let Some(cutoff) = fallback.cancel_cutoff(|| ws_client.queued_events()) {
                let mut reports = Vec::new();
                // The transport can reconnect before its notification reaches this loop
                if ws_client.active_connection_epoch() == fallback.recovered_epoch {
                    reports = dispatch_state.take_overdue_cancels(cutoff)
                        .into_iter().map(ExecutionReport::Order).collect();
                }
                Some((NautilusWsMessage::ExecutionReports(reports), None))
            } else {
                from_stream = true;
                ws_client.next_event_with_reconnect_epoch().await
            }
        }
        // Held reports outlive a closed stream until history has replayed
        event = async {
            match ws_client.next_event_with_reconnect_epoch().await {
                None if reading => std::future::pending().await,
                event => event,
            }
        } => {
            from_stream = true;
            event
        }
    };

    if from_stream && let Some((NautilusWsMessage::ExecutionReports(reports), _)) = &mut event {
        initial_recovery.hold(reports, dispatch_state);
    }

    // A recovered fill can also arrive on the resumed stream, and bracket sibling handling
    // counts a fill before dispatch drops its duplicate.
    if let Some((NautilusWsMessage::ExecutionReports(reports), _)) = &mut event {
        reports.retain(|report| match report {
            ExecutionReport::Fill(fill) => !dispatch_state.trade_emitted(&fill.trade_id),
            ExecutionReport::Order(order) => {
                if !from_history
                    && order.order_status == OrderStatus::Accepted
                    && order.trigger_price.is_none()
                {
                    dispatch_state.record_modify_acceptance(order);
                }

                true
            }
        });
    }

    event
}

fn ts_venue(report: &ExecutionReport) -> UnixNanos {
    match report {
        ExecutionReport::Order(report) => report.ts_last,
        ExecutionReport::Fill(report) => report.ts_event,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RecoveryWindow {
    ts_start: UnixNanos,
    epoch: u64,
}

type History = (
    anyhow::Result<Vec<HyperliquidOrderStatusEntry>>,
    HyperliquidFills,
);

// Raw history a read fetched, or its failure, with the recovery window it covers
type RecoveryHistory = (anyhow::Result<History>, RecoveryWindow);

async fn read_reconnect_history(
    ws_client: HyperliquidWebSocketClient,
    http_client: HyperliquidHttpClient,
    dispatch_state: Arc<WsDispatchState>,
    account_address: String,
    window: RecoveryWindow,
    follow_up_sender: tokio::sync::mpsc::UnboundedSender<RecoveryHistory>,
    task_spawner: TaskSpawner,
) -> RecoveryHistory {
    // History read before the venue resumes both streams could miss an event in between
    if let Err(e) = ws_client
        .wait_for_subscriptions_confirmed(RECONNECT_SUBSCRIPTION_TIMEOUT)
        .await
    {
        log::warn!("{e}; recovering missed execution reports regardless");
    }

    let history = read_history(&http_client, &account_address, None).await;
    spawn_follow_up_history_read(
        &http_client,
        &dispatch_state,
        &account_address,
        window,
        follow_up_sender,
        &task_spawner,
    );
    (history, window)
}

// The stream loop builds and replays the reports, so a slow read never holds back stream updates
fn spawn_follow_up_history_read(
    http_client: &HyperliquidHttpClient,
    dispatch_state: &Arc<WsDispatchState>,
    account_address: &str,
    window: RecoveryWindow,
    sender: tokio::sync::mpsc::UnboundedSender<RecoveryHistory>,
    task_spawner: &TaskSpawner,
) {
    let http_client = http_client.clone();
    let dispatch_state = Arc::clone(dispatch_state);
    let account_address = account_address.to_string();

    if let Err(e) = task_spawner.spawn(async move {
        tokio::time::sleep(RECONNECT_FOLLOW_UP_DELAY).await;
        // A failure reports too, so pending cancels stop waiting for this read
        let history = read_history(&http_client, &account_address, Some(&dispatch_state)).await;
        let _ = sender.send((history, window));
    }) {
        log::warn!("Skipping Hyperliquid follow-up history read after shutdown began: {e}");
    }
}

// Orders first: a fill precedes its order's terminal status, so the later fill read holds
// every fill behind a terminal status in the order snapshot.
async fn read_history(
    http_client: &HyperliquidHttpClient,
    account_address: &str,
    dispatch_state: Option<&WsDispatchState>,
) -> anyhow::Result<History> {
    let orders = http_client
        .info_historical_orders_scoped(account_address)
        .await
        .map(|response| response.rows)
        .context("failed to fetch historical orders");
    let orders = match orders {
        Err(e) if !dispatch_state.is_some_and(WsDispatchState::has_pending_cancels) => {
            return Err(e);
        }
        orders => orders,
    };
    let fills = http_client
        .info_user_fills_scoped(account_address)
        .await
        .map(|response| response.rows)
        .context("failed to fetch user fills")?;

    Ok((orders, fills))
}

fn reconnect_reports_from_history(
    mut fills: HyperliquidFills,
    mut orders: Vec<HyperliquidOrderStatusEntry>,
    ts_start: UnixNanos,
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    dispatch_state: &WsDispatchState,
) -> anyhow::Result<Vec<ExecutionReport>> {
    let start_ms = ts_start.as_millis();
    fills.retain(|fill| {
        fill.time >= start_ms
            || dispatch_state
                .pending_cancel_client_order_id(VenueOrderId::new(fill.oid.to_string()))
                .is_some()
    });
    orders.retain(|entry| entry.status_timestamp >= start_ms);

    let fill_cloids: AHashMap<VenueOrderId, Ustr> = fills
        .iter()
        .filter_map(|fill| {
            let cloid = fill.cloid.as_deref()?;
            Some((VenueOrderId::new(fill.oid.to_string()), Ustr::from(cloid)))
        })
        .collect();

    let mut reports = Vec::new();

    for mut report in http_client.fill_reports_from_response(fills, None)?.reports {
        if dispatch_state.trade_emitted(&report.trade_id) {
            continue;
        }

        if !report.is_settlement {
            report.client_order_id = fill_cloids
                .get(&report.venue_order_id)
                .and_then(|cloid| ws_client.get_cloid_mapping(cloid));
        }

        reports.push(ExecutionReport::Fill(report));
    }

    let order_reports = http_client
        .historical_order_status_reports_from_response(orders, None)?
        .reports
        .into_iter()
        .map(|mut report| {
            report.client_order_id = report
                .client_order_id
                .map(|cloid| ws_client.get_cloid_mapping(&cloid.inner()).unwrap_or(cloid));
            report
        })
        .collect();

    // The recovered fills carry the fill state; dispatch takes nothing from the marker
    reports.extend(
        resolve_order_legs(order_reports, dispatch_state)
            .into_iter()
            .filter(|report| report.order_status != OrderStatus::Filled)
            .map(ExecutionReport::Order),
    );

    // A leg's opening status precedes its fills, which precede its closing status. Legs placed in
    // one block share a timestamp, so within a millisecond each leg's events stay together in
    // placement order
    reports.sort_by_key(|report| match report {
        ExecutionReport::Order(report) if report.order_status.is_closed() => {
            (report.ts_last, venue_oid(report.venue_order_id), 2)
        }
        ExecutionReport::Order(report) => (report.ts_last, venue_oid(report.venue_order_id), 0),
        ExecutionReport::Fill(report) => (report.ts_event, venue_oid(report.venue_order_id), 1),
    });

    Ok(reports)
}

// Maps a CLOID to the client order ID it derives from and the venue order ID, when known
type UnindexedOrders = AHashMap<ClientOrderId, (ClientOrderId, Option<VenueOrderId>)>;

fn resolve_report_cloid(
    unindexed_orders: &UnindexedOrders,
    cloid: Option<ClientOrderId>,
    venue_order_id: VenueOrderId,
) -> Option<ClientOrderId> {
    match unindexed_orders.get(&cloid?) {
        // The venue accepts a repeated CLOID, so a known venue order ID must match
        Some((client_order_id, known)) if known.is_none_or(|known| known == venue_order_id) => {
            Some(*client_order_id)
        }
        _ => cloid,
    }
}

// History holds only the latest status of each venue order, so the legs of a modify read as already
// closed and a replacement the client never saw accepted shows no opening. Replays each tracked
// order's chain as the live stream would: every leg newer than the bound one opens in creation
// order ahead of its fills, so dispatch promotes through the chain one modify at a time, and only
// the newest leg's own status follows (an older leg's close is its cancel-replace).
fn resolve_order_legs(
    reports: Vec<OrderStatusReport>,
    dispatch_state: &WsDispatchState,
) -> Vec<OrderStatusReport> {
    let newest_legs = newest_resting_legs(&reports, dispatch_state);
    let mut resolved = Vec::with_capacity(reports.len());

    for report in reports {
        let Some((client_order_id, newest)) = report
            .client_order_id
            .and_then(|id| newest_legs.get(&id).map(|newest| (id, *newest)))
        else {
            resolved.push(report);
            continue;
        };

        if report.order_status == OrderStatus::Canceled {
            dispatch_state.record_closed_venue_order_id(report.venue_order_id);
        }

        let bound = dispatch_state.cached_venue_order_id(&client_order_id);
        let unseen = bound.is_none_or(|bound| venue_oid(bound) < venue_oid(report.venue_order_id));

        // An open row is its own opening, and a rejected row never rested, as when a modify
        // fails to place its replacement
        if unseen
            && !matches!(
                report.order_status,
                OrderStatus::Accepted | OrderStatus::Rejected
            )
        {
            resolved.push(opening_report(&report));
        }

        if report.venue_order_id != newest {
            continue;
        }

        resolved.push(report);
    }

    resolved
}

fn newest_resting_legs(
    reports: &[OrderStatusReport],
    dispatch_state: &WsDispatchState,
) -> AHashMap<ClientOrderId, VenueOrderId> {
    let mut newest_legs: AHashMap<ClientOrderId, VenueOrderId> = AHashMap::new();

    for report in reports {
        let Some(client_order_id) = report.client_order_id else {
            continue;
        };

        if report.order_status == OrderStatus::Rejected
            || dispatch_state.lookup_context(&client_order_id).is_none()
        {
            continue;
        }

        let newest = newest_legs
            .entry(client_order_id)
            .or_insert(report.venue_order_id);

        if venue_oid(report.venue_order_id) > venue_oid(*newest) {
            *newest = report.venue_order_id;
        }
    }

    newest_legs
}

fn opening_report(report: &OrderStatusReport) -> OrderStatusReport {
    let mut opening = report.clone();
    opening.order_status = OrderStatus::Accepted;
    opening.filled_qty = Quantity::zero(report.filled_qty.precision);
    opening.avg_px = None;
    opening.ts_last = report.ts_accepted;
    opening.report_id = UUID4::new();
    opening
}

fn staged_parent_terminal(
    report: &ExecutionReport,
    state: &WsDispatchState,
) -> Option<(ClientOrderId, UnixNanos, bool)> {
    let ExecutionReport::Order(report) = report else {
        return None;
    };

    match report.order_status {
        OrderStatus::Canceled | OrderStatus::Rejected | OrderStatus::Expired => {
            report.client_order_id.map(|client_order_id| {
                let has_fill = report.filled_qty.non_zero()
                    || state
                        .previous_filled_qty(&client_order_id)
                        .is_some_and(|qty| qty.non_zero());
                (client_order_id, report.ts_last, has_fill)
            })
        }
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct StagedBracketChild {
    order: OrderAny,
    request: HyperliquidExchangePlaceOrderRequest,
    slippage_bps: u32,
}

impl StagedBracketChild {
    fn validate_submission(&self) -> Result<(), OrderDeniedReason> {
        validate_order_instructions(&self.order)?;
        validate_derived_price(self.order.order_type(), self.request.price)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeldChildrenAction {
    Hold,
    Submit,
    Cancel,
}

struct RestoredBracket {
    parent: OrderAny,
    parent_request: HyperliquidExchangePlaceOrderRequest,
    action: HeldChildrenAction,
    staged_children: Vec<StagedBracketChild>,
    active_children: Vec<StagedBracketChild>,
    venue_order_ids: Vec<(ClientOrderId, VenueOrderId)>,
}

#[derive(Debug, Default)]
struct StagedBracketState {
    children_by_parent: AHashMap<ClientOrderId, Vec<StagedBracketChild>>,
    active_children: AHashMap<ClientOrderId, StagedBracketChild>,
    active_siblings: AHashMap<ClientOrderId, ClientOrderId>,
}

impl StagedBracketState {
    fn stage(&mut self, parent_id: ClientOrderId, children: Vec<StagedBracketChild>) {
        self.children_by_parent.insert(parent_id, children);
    }

    fn held_slippage_bps(&self, parent_id: &ClientOrderId, order: &OrderAny) -> Option<u32> {
        self.children_by_parent
            .get(parent_id)?
            .iter()
            .find(|child| {
                child.order.client_order_id() == order.client_order_id()
                    && child.order.init_id() == order.init_id()
            })
            .map(|child| child.slippage_bps)
    }

    fn activate(&mut self, parent_id: &ClientOrderId) -> Option<Vec<StagedBracketChild>> {
        let children = self.children_by_parent.remove(parent_id)?;
        self.track_active(&children);

        Some(children)
    }

    fn take_unsupported(
        &mut self,
        parent_id: &ClientOrderId,
    ) -> Vec<(OrderAny, OrderDeniedReason)> {
        let Some(children) = self.children_by_parent.get_mut(parent_id) else {
            return Vec::new();
        };

        let mut unsupported = Vec::new();
        children.retain(|child| match child.validate_submission() {
            Ok(()) => true,
            Err(reason) => {
                unsupported.push((child.order.clone(), reason));
                false
            }
        });

        if children.is_empty() {
            self.children_by_parent.remove(parent_id);
        }

        unsupported
    }

    fn restore_active(&mut self, children: &[StagedBracketChild]) {
        self.track_active(children);
    }

    fn track_active(&mut self, children: &[StagedBracketChild]) {
        for child in children {
            self.active_children
                .insert(child.order.client_order_id(), child.clone());
        }

        // A restored sibling can already be active, so link both directions
        for child in children {
            let child_id = child.order.client_order_id();
            if let Some(sibling_id) = child
                .order
                .linked_order_ids()
                .and_then(|ids| ids.iter().find(|id| self.active_children.contains_key(*id)))
            {
                self.active_siblings.insert(child_id, *sibling_id);
                self.active_siblings.insert(*sibling_id, child_id);
            }
        }
    }

    fn cancel_child(&mut self, child_id: &ClientOrderId) -> Option<OrderAny> {
        let parent_id = self
            .children_by_parent
            .iter()
            .find_map(|(parent_id, children)| {
                children
                    .iter()
                    .any(|child| child.order.client_order_id() == *child_id)
                    .then_some(*parent_id)
            })?;
        let children = self.children_by_parent.get_mut(&parent_id)?;
        let index = children
            .iter()
            .position(|child| child.order.client_order_id() == *child_id)?;
        let child = children.remove(index);

        if children.is_empty() {
            self.children_by_parent.remove(&parent_id);
        }

        Some(child.order)
    }

    fn cancel_for_parent(&mut self, parent_id: &ClientOrderId) -> Vec<OrderAny> {
        self.children_by_parent
            .remove(parent_id)
            .map_or_default(|children| children.into_iter().map(|child| child.order).collect())
    }

    fn take_staged_sibling(&mut self, client_order_id: &ClientOrderId) -> Option<OrderAny> {
        let child = self.active_children.get(client_order_id)?;
        let sibling_ids = child.order.linked_order_ids()?.to_vec();
        sibling_ids.iter().find_map(|id| self.cancel_child(id))
    }

    fn take_active_sibling(
        &mut self,
        client_order_id: &ClientOrderId,
    ) -> Option<StagedBracketChild> {
        self.active_children.remove(client_order_id);
        let sibling_id = self.active_siblings.remove(client_order_id)?;
        self.active_siblings.remove(&sibling_id);
        self.active_children.remove(&sibling_id)
    }

    fn is_leg(&self, client_order_id: &ClientOrderId) -> bool {
        self.children_by_parent.contains_key(client_order_id)
            || self.active_children.contains_key(client_order_id)
    }

    fn active_sibling(&self, client_order_id: &ClientOrderId) -> Option<StagedBracketChild> {
        self.active_siblings
            .get(client_order_id)
            .and_then(|sibling_id| self.active_children.get(sibling_id))
            .cloned()
    }
}

#[derive(Clone, Copy)]
struct OrderFillRecovery {
    context: OrderContext,
    venue_order_id: Option<VenueOrderId>,
    dispatch_venue_order_id: Option<VenueOrderId>,
    event_count: usize,
}

enum OrderFillEvidence {
    Skipped,
    BindingChanged,
    Collected(anyhow::Result<Vec<FillReport>>),
}

fn order_fill_recovery(
    order: &OrderAny,
    venue_order_id: Option<VenueOrderId>,
    dispatch_state: &WsDispatchState,
) -> Option<OrderFillRecovery> {
    let is_tracked_leg = match order.venue_order_ids().as_slice() {
        [id] => order.is_open() && Some(**id) == venue_order_id,
        [] if venue_order_id.is_some() => order.is_open() && !order.filled_qty().is_zero(),
        [] => order.status() == OrderStatus::Submitted,
        _ => false,
    };

    if order.order_type() != OrderType::Limit
        || order.is_quote_quantity()
        || order.is_reduce_only()
        || order.is_contingency()
        || order.linked_order_ids().is_some()
        || order.parent_order_id().is_some()
        || !is_tracked_leg
        || order.is_pending_update()
        || order.venue_order_id() != venue_order_id
        || order
            .events()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Updated(_)))
    {
        return None;
    }

    let client_order_id = order.client_order_id();
    let context = OrderContext::from(order);
    let dispatch_venue_order_id = dispatch_state.cached_venue_order_id(&client_order_id);
    // Acceptance can reach the cache and dispatch at different times
    if dispatch_state.lookup_context(&client_order_id) != Some(context)
        || venue_order_id
            .zip(dispatch_venue_order_id)
            .is_some_and(|(cached, dispatched)| cached != dispatched)
        || dispatch_state.has_pending_modify(&client_order_id)
    {
        return None;
    }

    Some(OrderFillRecovery {
        context,
        venue_order_id,
        dispatch_venue_order_id,
        event_count: order.events_ref().len(),
    })
}

async fn recover_query_order_fills(
    http_client: &HyperliquidHttpClient,
    account_address: &str,
    report: &OrderStatusReport,
    recovery: &OrderFillRecovery,
    dispatch_state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) -> anyhow::Result<()> {
    let OrderFillEvidence::Collected(fills) = collect_query_order_fill_evidence(
        http_client,
        account_address,
        report,
        recovery,
        dispatch_state,
    )
    .await
    else {
        return Ok(());
    };

    let client_order_id = recovery.context.identity.client_order_id;
    if !query_order_recovery_is_current(dispatch_state, recovery, report) {
        log::warn!(
            "Discarding query fill recovery for {client_order_id}: order binding or terms changed"
        );
        return Ok(());
    }

    let fills = fills.with_context(|| format!("failed to recover fills for {client_order_id}"))?;
    for fill in fills {
        emitter.send_fill_report(fill);
    }

    Ok(())
}

async fn collect_query_order_fill_evidence(
    http_client: &HyperliquidHttpClient,
    account_address: &str,
    report: &OrderStatusReport,
    recovery: &OrderFillRecovery,
    dispatch_state: &WsDispatchState,
) -> OrderFillEvidence {
    let context = &recovery.context;
    let client_order_id = context.identity.client_order_id;
    let cloid = http_client
        .cached_client_order_id_cloid(&client_order_id)
        .unwrap_or_else(|| Cloid::from_client_order_id(client_order_id));
    let cloid_hex = cloid.to_hex();

    if report.order_status != OrderStatus::Filled
        || report.reduce_only
        || report.order_type != OrderType::Limit
        || report.instrument_id != context.identity.instrument_id
        || report.order_side != Some(context.identity.order_side)
        || report.quantity != context.quantity
        || report.filled_qty != context.quantity
        || report
            .client_order_id
            .is_some_and(|id| id != client_order_id && id.as_str() != cloid_hex)
        || (recovery.dispatch_venue_order_id.is_none()
            && recovery
                .venue_order_id
                .is_some_and(|id| id != report.venue_order_id))
    {
        return OrderFillEvidence::Skipped;
    }

    if is_binding_changed(
        dispatch_state,
        &client_order_id,
        recovery.dispatch_venue_order_id,
        report,
    ) {
        return OrderFillEvidence::BindingChanged;
    }

    match collect_query_order_fills(http_client, account_address, report, context, cloid).await {
        Err(e) if !e.is::<FillCommissionError>() => {
            log::warn!("Failed to recover fills for {client_order_id}: {e:#}");
            OrderFillEvidence::Collected(Ok(Vec::new()))
        }
        result => OrderFillEvidence::Collected(result),
    }
}

fn query_order_recovery_is_current(
    dispatch_state: &WsDispatchState,
    recovery: &OrderFillRecovery,
    report: &OrderStatusReport,
) -> bool {
    let context = &recovery.context;
    let id = context.identity.client_order_id;
    dispatch_state.lookup_context(&id) == Some(*context)
        && !is_binding_changed(
            dispatch_state,
            &id,
            recovery.dispatch_venue_order_id,
            report,
        )
        && !dispatch_state.has_pending_modify(&id)
}

// Only a query that started without a venue order ID may still be unbound
fn is_binding_changed(
    dispatch_state: &WsDispatchState,
    client_order_id: &ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
    report: &OrderStatusReport,
) -> bool {
    match dispatch_state.cached_venue_order_id(client_order_id) {
        Some(bound) => bound != report.venue_order_id,
        None => venue_order_id.is_some(),
    }
}

async fn collect_query_order_fills(
    http_client: &HyperliquidHttpClient,
    account_address: &str,
    report: &OrderStatusReport,
    context: &OrderContext,
    cloid: Cloid,
) -> anyhow::Result<Vec<FillReport>> {
    if http_client.get_account_address()? != account_address {
        anyhow::bail!("fill history account does not match the execution account");
    }

    let oid = report.venue_order_id.as_str().parse::<u64>()?;
    let mut fills = http_client
        .info_query_order_fills(account_address, oid, report, cloid)
        .await?;
    fills.retain(|fill| {
        !matches!(fill.dir, HyperliquidFillDirection::Settlement)
            && http_client.allows_venue_coin(&fill.coin)
    });

    if let Some(fill) = fills
        .iter()
        .find(|fill| fill.time.checked_mul(1_000_000).is_none())
    {
        anyhow::bail!("invalid fill timestamp for venue order {}", fill.oid);
    }

    for fill in fills.iter().filter(|fill| fill.oid == oid) {
        let fill_cloid = fill
            .cloid
            .as_deref()
            .map(Cloid::from_hex)
            .transpose()
            .map_err(anyhow::Error::msg)?;

        if fill_cloid.is_some_and(|value| value != cloid)
            || fill.sz <= Decimal::ZERO
            || fill.px <= Decimal::ZERO
        {
            anyhow::bail!("invalid fill CLOID, quantity, or price for venue order {oid}");
        }
    }

    let mut sweep = http_client.fill_reports_from_response(&fills, None)?;
    if !sweep.complete {
        anyhow::bail!("fill history could not be fully resolved or parsed");
    }

    for (raw, parsed) in fills.iter().zip(&mut sweep.reports) {
        if raw.oid != oid {
            continue;
        }

        if raw.sz != parsed.last_qty.as_decimal()
            || raw.px != parsed.last_px.as_decimal()
            || raw.fee != parsed.commission.as_decimal()
        {
            anyhow::bail!(
                "fill quantity, price, or commission loses precision for venue order {oid}"
            );
        }

        parsed.client_order_id = Some(context.identity.client_order_id);
    }

    validate_query_order_fills(sweep.reports, report, context)
}

fn validate_query_order_fills(
    fills: Vec<FillReport>,
    report: &OrderStatusReport,
    context: &OrderContext,
) -> anyhow::Result<Vec<FillReport>> {
    let venue_order_id = report.venue_order_id;
    let client_order_id = context.identity.client_order_id;
    let mut unique: AHashMap<_, FillReport> = AHashMap::new();
    let mut filled_qty = Decimal::ZERO;

    for mut fill in fills {
        if fill.venue_order_id != venue_order_id {
            continue;
        }

        if fill.account_id != report.account_id
            || fill.instrument_id != report.instrument_id
            || fill.order_side != context.identity.order_side
            || fill.client_order_id.is_some_and(|id| id != client_order_id)
            || fill.last_qty.is_zero()
        {
            anyhow::bail!("fill identity or quantity mismatch for venue order {venue_order_id}");
        }

        fill.client_order_id = Some(client_order_id);
        if let Some(previous) = unique.get(&fill.trade_id) {
            if !same_fill_report(previous, &fill) {
                anyhow::bail!(
                    "conflicting duplicate trade {} for venue order {venue_order_id}",
                    fill.trade_id
                );
            }

            continue;
        }

        filled_qty += fill.last_qty.as_decimal();
        unique.insert(fill.trade_id, fill);
    }

    if filled_qty != report.filled_qty.as_decimal() || filled_qty != context.quantity.as_decimal() {
        anyhow::bail!(
            "incomplete fills for venue order {venue_order_id}: expected {}, recovered {filled_qty}",
            context.quantity,
        );
    }

    let mut fills: Vec<_> = unique.into_values().collect();
    fills.sort_by_key(|fill| (fill.ts_event, fill.trade_id));
    Ok(fills)
}

fn attach_known_client_order_id(report: &mut OrderStatusReport, client_order_id: ClientOrderId) {
    if report.client_order_id.is_none() {
        report.client_order_id = Some(client_order_id);
    }
}

fn link_queried_report(
    http_client: &HyperliquidHttpClient,
    report: &mut OrderStatusReport,
    client_order_id: ClientOrderId,
    tracked_cancel: bool,
) {
    if tracked_cancel || (report.reduce_only && report.order_status == OrderStatus::Canceled) {
        let cloid = http_client
            .cached_client_order_id_cloid(&client_order_id)
            .unwrap_or_else(|| Cloid::from_client_order_id(client_order_id));
        if report
            .client_order_id
            .is_some_and(|id| Cloid::from_hex(id.as_str()).ok() == Some(cloid))
        {
            report.client_order_id = Some(client_order_id);
        }
    }

    attach_known_client_order_id(report, client_order_id);
}

fn publish_queried_order_report(
    emitter: &ExecutionEventEmitter,
    mut report: OrderStatusReport,
    mut fills: Vec<FillReport>,
) {
    if fills.is_empty() {
        emitter.send_order_status_report(report);
        return;
    }

    if report.quantity.is_zero() || report.order_type == OrderType::Limit && report.price.is_none()
    {
        emitter.send_order_status_report(report);

        for mut fill in fills {
            fill.client_order_id = None;
            emitter.send_fill_report(fill);
        }
    } else {
        let total = fills.iter().map(|fill| fill.last_qty.as_decimal()).sum();
        if let Ok(filled_qty) = Quantity::from_decimal_dp(total, report.filled_qty.precision) {
            report.filled_qty = filled_qty;
        }

        for fill in &mut fills {
            fill.client_order_id = report.client_order_id;
        }

        emitter.send_order_with_fills(report, fills);
    }
}

// During a tracked cancel-replace the cached venue_order_id is still the old
// leg, so only its `Canceled` must be dropped (it would wrongly terminate the
// live order); a late `Filled` or any other status is forwarded for recovery.
fn is_inflight_modify_old_leg_cancel(
    dispatch_state: &WsDispatchState,
    client_order_id: &ClientOrderId,
    report: &OrderStatusReport,
) -> bool {
    report.order_status == OrderStatus::Canceled
        && dispatch_state.pending_modify_contains_old(client_order_id, report.venue_order_id)
}

fn remove_generated_modify_cloid(
    http_client: &HyperliquidHttpClient,
    ws_client: &HyperliquidWebSocketClient,
    generated_modify_cloid: Option<(ClientOrderId, Cloid)>,
) {
    let Some((client_order_id, cloid)) = generated_modify_cloid else {
        return;
    };

    if http_client.cached_client_order_id_cloid(&client_order_id) != Some(cloid) {
        return;
    }

    let cloid_hex = Ustr::from(&cloid.to_hex());
    ws_client.remove_cloid_mapping(&cloid_hex);
    http_client.remove_client_order_id_cloid(&client_order_id);
}

#[derive(Clone)]
struct CancelEntry {
    command_id: UUID4,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
    symbol: Ustr,
    fast: bool,
}

struct CancelDispatch {
    cloid_requests: Vec<(HyperliquidExchangeCancelByCloidRequest, CancelEntry)>,
    oid_requests: Vec<(HyperliquidExchangeCancelOrderRequest, CancelEntry)>,
}

impl CancelDispatch {
    fn new() -> Self {
        Self {
            cloid_requests: Vec::new(),
            oid_requests: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.cloid_requests.is_empty() && self.oid_requests.is_empty()
    }

    fn push(
        &mut self,
        entry: &CancelEntry,
        asset: u32,
        http_client: &HyperliquidHttpClient,
    ) -> Result<(), CommandFailure> {
        if let Some(cloid) = http_client.cached_client_order_id_cloid(&entry.client_order_id) {
            self.cloid_requests.push((
                HyperliquidExchangeCancelByCloidRequest { asset, cloid },
                entry.clone(),
            ));
        } else if let Some(venue_order_id) = entry.venue_order_id {
            match venue_order_id.as_str().parse::<u64>() {
                Ok(oid) => {
                    self.oid_requests.push((
                        HyperliquidExchangeCancelOrderRequest { asset, oid },
                        entry.clone(),
                    ));
                }
                Err(_) => {
                    return Err(CommandFailure::not_sent("Invalid venue order ID format"));
                }
            }
        } else {
            let cloid = http_client.get_or_generate_client_order_id_cloid(entry.client_order_id);
            self.cloid_requests.push((
                HyperliquidExchangeCancelByCloidRequest { asset, cloid },
                entry.clone(),
            ));
        }
        Ok(())
    }
}

fn classify_post_failure(failure: PostRequestError) -> CommandFailure {
    let (error, outcome) = match failure {
        PostRequestError::BeforeDispatch(error) => {
            let outcome = CommandFailure::not_sent(error.to_string());
            (error, outcome)
        }
        PostRequestError::AfterDispatch(error) => {
            let outcome = CommandFailure::ambiguous(error.to_string());
            (error, outcome)
        }
        PostRequestError::Rejected { error, reason } => {
            (error, CommandFailure::venue_rejected(reason))
        }
    };

    log::debug!("WebSocket command failed: {error}");
    outcome
}

fn emit_modify_failure(
    emitter: &ExecutionEventEmitter,
    command: &ModifyOrder,
    venue_order_id: Option<VenueOrderId>,
    failure: CommandFailure,
    ts_event: UnixNanos,
) {
    match failure {
        CommandFailure::NotSent(reason) => {
            emitter.emit_order_modify_denied_event(
                command.strategy_id,
                command.instrument_id,
                command.client_order_id,
                venue_order_id,
                &reason,
                ts_event,
                Some(command.command_id),
            );
        }
        CommandFailure::VenueRejected(reason) => {
            emitter.emit_order_modify_rejected_event(
                command.strategy_id,
                command.instrument_id,
                command.client_order_id,
                venue_order_id,
                &reason,
                ts_event,
                Some(command.command_id),
            );
        }
        CommandFailure::Ambiguous(reason) => {
            log::warn!(
                "Modify outcome unknown for {}: {reason}; awaiting reconciliation",
                command.client_order_id
            );
        }
    }
}

fn emit_cancel_failure(
    emitter: &ExecutionEventEmitter,
    entry: &CancelEntry,
    failure: CommandFailure,
    ts_event: UnixNanos,
) {
    match failure {
        CommandFailure::NotSent(reason) => {
            emitter.emit_order_cancel_denied_event(
                entry.strategy_id,
                entry.instrument_id,
                entry.client_order_id,
                entry.venue_order_id,
                &reason,
                ts_event,
                Some(entry.command_id),
            );
        }
        CommandFailure::VenueRejected(reason) => {
            emitter.emit_order_cancel_rejected_event(
                entry.strategy_id,
                entry.instrument_id,
                entry.client_order_id,
                entry.venue_order_id,
                &reason,
                ts_event,
                Some(entry.command_id),
            );
        }
        CommandFailure::Ambiguous(reason) => {
            log::warn!(
                "Cancel outcome unknown for {}: {reason}; awaiting reconciliation",
                entry.client_order_id
            );
        }
    }
}

async fn submit_cancel_dispatch(
    label: &str,
    dispatch: CancelDispatch,
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
) {
    let CancelDispatch {
        cloid_requests,
        oid_requests,
    } = dispatch;

    let (fast_cloid_requests, fast_cloid_entries, cloid_requests, cloid_entries) =
        split_fast_cancel_requests(cloid_requests);

    if !fast_cloid_requests.is_empty() {
        let action = HyperliquidExchangeAction::CancelByCloid {
            cancels: fast_cloid_requests,
            fast: Some(true),
        };
        submit_cancel_action(
            label,
            action,
            &fast_cloid_entries,
            ws_client,
            http_client,
            emitter,
            clock,
        )
        .await;
    }

    if !cloid_requests.is_empty() {
        let action = HyperliquidExchangeAction::CancelByCloid {
            cancels: cloid_requests,
            fast: None,
        };
        submit_cancel_action(
            label,
            action,
            &cloid_entries,
            ws_client,
            http_client,
            emitter,
            clock,
        )
        .await;
    }

    let (fast_oid_requests, fast_oid_entries, oid_requests, oid_entries) =
        split_fast_cancel_requests(oid_requests);

    if !fast_oid_requests.is_empty() {
        let action = HyperliquidExchangeAction::Cancel {
            cancels: fast_oid_requests,
            fast: Some(true),
        };
        submit_cancel_action(
            label,
            action,
            &fast_oid_entries,
            ws_client,
            http_client,
            emitter,
            clock,
        )
        .await;
    }

    if !oid_requests.is_empty() {
        let action = HyperliquidExchangeAction::Cancel {
            cancels: oid_requests,
            fast: None,
        };
        submit_cancel_action(
            label,
            action,
            &oid_entries,
            ws_client,
            http_client,
            emitter,
            clock,
        )
        .await;
    }
}

fn split_fast_cancel_requests<T>(
    requests: Vec<(T, CancelEntry)>,
) -> (Vec<T>, Vec<CancelEntry>, Vec<T>, Vec<CancelEntry>) {
    let mut fast_requests = Vec::new();
    let mut fast_entries = Vec::new();
    let mut requests_without_fast = Vec::new();
    let mut entries_without_fast = Vec::new();

    for (request, entry) in requests {
        if entry.fast {
            fast_requests.push(request);
            fast_entries.push(entry);
        } else {
            requests_without_fast.push(request);
            entries_without_fast.push(entry);
        }
    }

    (
        fast_requests,
        fast_entries,
        requests_without_fast,
        entries_without_fast,
    )
}

async fn submit_cancel_action(
    label: &str,
    action: HyperliquidExchangeAction,
    sent_entries: &[CancelEntry],
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
) {
    match ws_client
        .post_action_command(http_client, &action)
        .await
        .map_err(classify_post_failure)
    {
        Ok(response) => {
            let inner_errors = extract_inner_errors(&response);
            let ts = clock.get_time_ns();

            if inner_errors.is_empty() {
                log::debug!("{label} submitted successfully: {response:?}");
            } else if let Some(reason) =
                cancel_status_count_mismatch_reason(label, sent_entries.len(), inner_errors.len())
            {
                log::warn!("{reason}");
            } else {
                for (entry, error) in sent_entries.iter().zip(inner_errors) {
                    if let Some(reason) = error {
                        emit_cancel_failure(
                            emitter,
                            entry,
                            CommandFailure::venue_rejected(reason),
                            ts,
                        );
                    }
                }
            }
        }
        Err(failure) => {
            for entry in sent_entries {
                emit_cancel_failure(emitter, entry, failure.clone(), clock.get_time_ns());
            }
        }
    }
}

/// Registers an order's context in the dispatch state so its subsequent
/// WebSocket lifecycle can route through the typed-event path.
///
/// Quote-quantity orders submit a quote amount (e.g. 100 USD) but the venue
/// reports fills in base units. Comparing those two when deciding whether an
/// order is fully filled would leave the order stuck "open" forever, so they
/// flow through the untracked path and the engine reconciles them from
/// status reports instead.
fn register_order_context_into(state: &WsDispatchState, order: &OrderAny) {
    let context = OrderContext::from(order);
    if context.is_quote_quantity {
        return;
    }

    state.register_context(context);
    state.mark_submission_pending(context.identity.client_order_id);
}

fn order_normal_tpsl_submission(
    orders: Vec<OrderAny>,
    requests: Vec<HyperliquidExchangePlaceOrderRequest>,
    grouping: HyperliquidExchangeGrouping,
) -> (Vec<OrderAny>, Vec<HyperliquidExchangePlaceOrderRequest>) {
    if grouping != HyperliquidExchangeGrouping::NormalTpsl {
        return (orders, requests);
    }

    let mut pairs: Vec<_> = orders.into_iter().zip(requests).collect();
    pairs.sort_by_key(|(order, request)| {
        if !order.is_reduce_only() {
            0
        } else if matches!(
            &request.kind,
            HyperliquidExchangeOrderKind::Trigger { trigger }
                if trigger.tpsl == HyperliquidExchangeTpSl::Sl
        ) {
            2
        } else {
            1
        }
    });

    pairs.into_iter().unzip()
}

fn has_linked_orders(orders: &[OrderAny]) -> bool {
    orders.iter().any(|order| {
        order.contingency_type().is_some()
            || order.parent_order_id().is_some()
            || order.linked_order_ids().is_some_and(|ids| !ids.is_empty())
    })
}

fn submission_validation_reason(
    error: &anyhow::Error,
    detail: impl FnOnce(&anyhow::Error) -> String,
) -> String {
    error.downcast_ref::<OrderDeniedReason>().map_or_else(
        || {
            OrderDeniedReason::ValidationFailed {
                detail: detail(error),
            }
            .to_string()
        },
        ToString::to_string,
    )
}

/// Validates that an order is acceptable for submission to Hyperliquid.
///
/// Checks symbol format, order type support, and HIP-4-specific restrictions
/// (no reduce-only, no trigger order types on outcome side tokens).
///
/// # Errors
///
/// Returns an error if validation fails. The error describes the first failure encountered.
pub fn validate_order_for_hyperliquid(order: &OrderAny) -> anyhow::Result<()> {
    let instrument_id = order.instrument_id();
    let symbol = instrument_id.symbol.as_str();
    let product_type = HyperliquidProductType::from_symbol(symbol).map_err(|_| {
        anyhow::anyhow!(
            "Unsupported instrument symbol format for Hyperliquid: {symbol} \
             (expected -PERP, -SPOT, or HIP-4 outcome `{{N}}-{{YES|NO}}-OUTCOME`)"
        )
    })?;

    let order_type = order.order_type();
    let unsupported_type = OrderDeniedReason::UnsupportedOrderType { order_type };
    anyhow::ensure!(
        HYPERLIQUID_SUPPORTED_ORDER_TYPES.contains(&order_type),
        unsupported_type,
    );

    // HIP-4 outcomes are fully-collateralized side tokens with no margin,
    // funding, or trigger machinery. Reject features that don't apply.
    if product_type == HyperliquidProductType::Outcome {
        if order.is_reduce_only() {
            anyhow::bail!("Reduce-only is not supported for Hyperliquid HIP-4 outcomes: {symbol}");
        }

        anyhow::ensure!(
            matches!(order_type, OrderType::Market | OrderType::Limit),
            unsupported_type
        );
    }

    if matches!(
        order.order_type(),
        OrderType::StopMarket
            | OrderType::StopLimit
            | OrderType::MarketIfTouched
            | OrderType::LimitIfTouched
    ) && order.trigger_price().is_none()
    {
        anyhow::bail!(
            "Conditional orders require a trigger price for Hyperliquid: {:?}",
            order.order_type()
        );
    }

    if matches!(
        order.order_type(),
        OrderType::Limit | OrderType::StopLimit | OrderType::LimitIfTouched
    ) && order.price().is_none()
    {
        anyhow::bail!(
            "Limit orders require a limit price for Hyperliquid: {:?}",
            order.order_type()
        );
    }

    Ok(())
}

fn can_fast_cancel_order(order_type: Option<OrderType>) -> bool {
    matches!(order_type, Some(OrderType::Market | OrderType::Limit))
}

fn cancel_status_count_mismatch_reason(
    label: &str,
    expected_count: usize,
    actual_count: usize,
) -> Option<String> {
    (actual_count != 0 && actual_count != expected_count).then(|| {
        format!(
            "{label} response status count mismatch: expected {expected_count}, received {actual_count}"
        )
    })
}

#[expect(clippy::too_many_arguments)]
async fn post_order_batch(
    label: &str,
    orders: Vec<OrderAny>,
    requests: Vec<HyperliquidExchangePlaceOrderRequest>,
    grouping: HyperliquidExchangeGrouping,
    builder: Option<crate::http::models::HyperliquidExchangeBuilderFee>,
    emitter: &ExecutionEventEmitter,
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    dispatch_state: Arc<WsDispatchState>,
    staged_brackets: Arc<Mutex<StagedBracketState>>,
    clock: &'static AtomicTime,
    task_spawner: TaskSpawner,
    causation_id: Option<UUID4>,
) {
    let cloid_hexes: Vec<Ustr> = requests
        .iter()
        .map(|request| {
            Ustr::from(
                &request
                    .cloid
                    .expect("order conversion must set a CLOID")
                    .to_hex(),
            )
        })
        .collect();
    let action = HyperliquidExchangeAction::Order {
        orders: requests,
        grouping,
        builder,
    };
    let rejection_route = PostRejectionRoute::with_staged_brackets(
        emitter,
        ws_client,
        http_client,
        dispatch_state,
        staged_brackets,
        task_spawner,
        causation_id,
    );

    match ws_client
        .post_action_command(http_client, &action)
        .await
        .map_err(classify_post_failure)
    {
        Ok(response) => {
            let inner_errors = extract_inner_errors(&response);
            let ts = clock.get_time_ns();

            if inner_errors.len() == orders.len() {
                for ((order, cloid_hex), error) in orders
                    .iter()
                    .zip(cloid_hexes.iter())
                    .zip(inner_errors.iter())
                {
                    if let Some(error_msg) = error {
                        log::debug!(
                            "Order {} rejected by exchange: {error_msg}",
                            order.client_order_id(),
                        );
                        rejection_route.emit_once(order, error_msg, ts, cloid_hex);
                    }
                }
            } else if orders.len() > 1
                && inner_errors.len() == 1
                && let Some(error_msg) = inner_errors[0].as_ref()
            {
                log::debug!(
                    "{label} rejected by deterministic whole-batch validation: {error_msg}",
                );

                for (order, cloid_hex) in orders.iter().zip(cloid_hexes.iter()) {
                    rejection_route.emit_once(order, error_msg, ts, cloid_hex);
                }
            } else if !inner_errors.is_empty() {
                log::warn!(
                    "{label} returned {} statuses for {} orders; preserving unresolved identities \
                     for WebSocket or startup reconciliation",
                    inner_errors.len(),
                    orders.len(),
                );
            } else {
                log::debug!("{label} submitted successfully: {response:?}");
            }
        }
        Err(CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason)) => {
            let ts = clock.get_time_ns();
            for (order, cloid_hex) in orders.iter().zip(&cloid_hexes) {
                rejection_route.emit_once(order, &reason, ts, cloid_hex);
            }
        }
        Err(CommandFailure::Ambiguous(reason)) => {
            log::warn!("{label} outcome unknown: {reason}; awaiting reconciliation");
        }
    }

    let ts = clock.get_time_ns();
    for (order, cloid_hex) in orders.iter().zip(cloid_hexes.iter()) {
        rejection_route.resolve_without_post_rejection(order, ts, cloid_hex);
    }
}

// Restore can hold a child from an earlier version that submission would now deny
fn release_staged_children(
    parent_id: &ClientOrderId,
    staged_brackets: &Mutex<StagedBracketState>,
    emitter: &ExecutionEventEmitter,
    causation_id: Option<UUID4>,
) -> Option<Vec<StagedBracketChild>> {
    let (unsupported, children) = {
        let mut state = staged_brackets.lock();
        (state.take_unsupported(parent_id), state.activate(parent_id))
    };

    for (order, reason) in &unsupported {
        emitter.emit_order_denied(order, &reason.to_string(), causation_id);
    }

    children
}

#[expect(clippy::too_many_arguments)]
fn spawn_staged_children(
    children: Vec<StagedBracketChild>,
    emitter: &ExecutionEventEmitter,
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    dispatch_state: Arc<WsDispatchState>,
    staged_brackets: Arc<Mutex<StagedBracketState>>,
    builder: Option<crate::http::models::HyperliquidExchangeBuilderFee>,
    clock: &'static AtomicTime,
    task_spawner: &TaskSpawner,
    causation_id: Option<UUID4>,
) {
    let (orders, requests): (Vec<_>, Vec<_>) = children
        .into_iter()
        .map(|child| (child.order, child.request))
        .unzip();

    let denied_orders = orders.clone();
    let task_emitter = emitter.clone();
    let ws_client = ws_client.clone();
    let http_client = http_client.clone();
    let child_spawner = task_spawner.clone();

    // Startup mass status can begin before the task runs, and matches reports by CLOID
    for (order, request) in orders.iter().zip(requests.iter()) {
        let cloid = request.cloid.expect("order conversion must set a CLOID");
        http_client.cache_client_order_id_cloid(order.client_order_id(), cloid);
    }

    if let Err(e) = task_spawner.spawn(async move {
        for (order, request) in orders.iter().zip(requests.iter()) {
            let cloid = request.cloid.expect("order conversion must set a CLOID");
            ws_client.cache_order_cloid_mapping(
                Ustr::from(&cloid.to_hex()),
                order.client_order_id(),
                Some(request.reduce_only),
            );
            register_order_context_into(&dispatch_state, order);
            task_emitter.emit_order_submitted(order, causation_id);
        }

        post_order_batch(
            "Bracket child batch",
            orders,
            requests,
            HyperliquidExchangeGrouping::Na,
            builder,
            &task_emitter,
            &ws_client,
            &http_client,
            dispatch_state,
            staged_brackets,
            clock,
            child_spawner,
            causation_id,
        )
        .await;
    }) {
        log::warn!("Skipping Hyperliquid bracket child batch after shutdown began: {e}");

        for order in &denied_orders {
            emitter.emit_order_denied(
                order,
                &OrderDeniedReason::SubmitFailed {
                    detail: TASK_SHUTDOWN_DENIAL_REASON.to_string(),
                }
                .to_string(),
                causation_id,
            );
        }
    }
}

fn spawn_active_sibling_cancel(
    sibling: StagedBracketChild,
    emitter: &ExecutionEventEmitter,
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    dispatch_state: &WsDispatchState,
    task_spawner: &TaskSpawner,
) {
    let client_order_id = sibling.order.client_order_id();
    let Some(cloid) = sibling.request.cloid else {
        log::error!("Cannot cancel OUO sibling {client_order_id}: missing CLOID");
        return;
    };
    let venue_order_id = dispatch_state.cached_venue_order_id(&client_order_id);
    let action = HyperliquidExchangeAction::CancelByCloid {
        cancels: vec![HyperliquidExchangeCancelByCloidRequest {
            asset: sibling.request.asset,
            cloid,
        }],
        fast: can_fast_cancel_order(Some(sibling.order.order_type())).then_some(true),
    };
    let emitter = emitter.clone();
    let ws_client = ws_client.clone();
    let http_client = http_client.clone();

    if let Err(e) = task_spawner.spawn(async move {
        match ws_client.post_action_exec(&http_client, &action).await {
            Ok(response) if response.is_ok() => {
                if let Some(error) = extract_inner_error(&response) {
                    emitter.emit_order_cancel_rejected(
                        &sibling.order,
                        venue_order_id,
                        &error,
                        get_atomic_clock_realtime().get_time_ns(),
                        None,
                    );
                }
            }
            Ok(response) => {
                log::warn!(
                    "OUO sibling cancel for {client_order_id} returned an ambiguous response; \
                     awaiting WebSocket or startup reconciliation: {}",
                    extract_error_message(&response),
                );
            }
            Err(e) => {
                log::warn!(
                    "OUO sibling cancel for {client_order_id} failed; awaiting WebSocket or \
                     startup reconciliation: {e}",
                );
            }
        }
    }) {
        log::warn!("Skipping Hyperliquid sibling cancellation after shutdown began: {e}");
    }
}

fn spawn_active_sibling_resize(
    sibling: StagedBracketChild,
    target_total_qty: Quantity,
    emitter: &ExecutionEventEmitter,
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    dispatch_state: &Arc<WsDispatchState>,
    task_spawner: &TaskSpawner,
) {
    let client_order_id = sibling.order.client_order_id();
    let Some(old_venue_order_id) = dispatch_state.cached_venue_order_id(&client_order_id) else {
        log::warn!(
            "Cannot resize OUO sibling {client_order_id}: venue order ID not known; awaiting \
             WebSocket or startup reconciliation",
        );
        return;
    };
    let filled_qty = dispatch_state
        .previous_filled_qty(&client_order_id)
        .unwrap_or_else(|| Quantity::zero(target_total_qty.precision));
    let Some(order) = build_ouo_resize_request(&sibling, target_total_qty, filled_qty) else {
        spawn_active_sibling_cancel(
            sibling,
            emitter,
            ws_client,
            http_client,
            dispatch_state,
            task_spawner,
        );
        return;
    };
    let Some(cloid) = order.cloid else {
        log::error!("Cannot resize OUO sibling {client_order_id}: missing CLOID");
        return;
    };

    let generation = dispatch_state.mark_pending_modify(
        client_order_id,
        old_venue_order_id,
        target_total_qty,
        None,
    );
    dispatch_state.stash_modify_request(client_order_id, order.clone());
    let action = HyperliquidExchangeAction::Modify {
        modify: HyperliquidExchangeModifyOrderRequest {
            oid: HyperliquidExchangeModifyTarget::Cloid(cloid),
            order,
        },
    };
    let ws_client = ws_client.clone();
    let http_client = http_client.clone();
    let dispatch_state = dispatch_state.clone();

    if let Err(e) = task_spawner.spawn(async move {
        match ws_client.post_action_exec(&http_client, &action).await {
            Ok(response) if response.is_ok() && extract_inner_error(&response).is_none() => {
                log::debug!("OUO sibling resize submitted for {client_order_id}");
            }
            Ok(response) => {
                dispatch_state.clear_modify_generation(&client_order_id, generation);
                log::warn!(
                    "OUO sibling resize for {client_order_id} rejected: {}",
                    extract_inner_error(&response)
                        .unwrap_or_else(|| extract_error_message(&response)),
                );
            }
            Err(e) if e.is_transport_error() => {
                log::warn!(
                    "OUO sibling resize transport failure for {client_order_id}: {e}; awaiting \
                     WebSocket or startup reconciliation",
                );
            }
            Err(e) => {
                dispatch_state.clear_modify_generation(&client_order_id, generation);
                log::warn!("OUO sibling resize failed for {client_order_id}: {e}");
            }
        }
    }) {
        log::warn!("Skipping Hyperliquid sibling resize after shutdown began: {e}");
    }
}

fn build_ouo_resize_request(
    sibling: &StagedBracketChild,
    target_total_qty: Quantity,
    filled_qty: Quantity,
) -> Option<HyperliquidExchangePlaceOrderRequest> {
    if target_total_qty <= filled_qty {
        return None;
    }

    let mut request = sibling.request.clone();
    request.size = (target_total_qty - filled_qty).as_decimal().normalize();
    Some(request)
}

struct PostRejectionRoute {
    emitter: ExecutionEventEmitter,
    ws_client: HyperliquidWebSocketClient,
    http_client: HyperliquidHttpClient,
    dispatch_state: Arc<WsDispatchState>,
    staged_brackets: Arc<Mutex<StagedBracketState>>,
    task_spawner: TaskSpawner,
    causation_id: Option<UUID4>,
}

impl PostRejectionRoute {
    fn new(
        emitter: &ExecutionEventEmitter,
        ws_client: &HyperliquidWebSocketClient,
        http_client: &HyperliquidHttpClient,
        dispatch_state: Arc<WsDispatchState>,
        task_spawner: TaskSpawner,
        causation_id: Option<UUID4>,
    ) -> Self {
        Self {
            emitter: emitter.clone(),
            ws_client: ws_client.clone(),
            http_client: http_client.clone(),
            dispatch_state,
            staged_brackets: Arc::new(Mutex::new(StagedBracketState::default())),
            task_spawner,
            causation_id,
        }
    }

    fn with_staged_brackets(
        emitter: &ExecutionEventEmitter,
        ws_client: &HyperliquidWebSocketClient,
        http_client: &HyperliquidHttpClient,
        dispatch_state: Arc<WsDispatchState>,
        staged_brackets: Arc<Mutex<StagedBracketState>>,
        task_spawner: TaskSpawner,
        causation_id: Option<UUID4>,
    ) -> Self {
        Self {
            emitter: emitter.clone(),
            ws_client: ws_client.clone(),
            http_client: http_client.clone(),
            dispatch_state,
            staged_brackets,
            task_spawner,
            causation_id,
        }
    }

    fn emit_once(
        &self,
        order: &OrderAny,
        reason: &str,
        ts_event: UnixNanos,
        cloid_hex: &Ustr,
    ) -> bool {
        let client_order_id = order.client_order_id();
        let rejection = self.dispatch_state.resolve_submission(&client_order_id);
        let has_fills = self
            .dispatch_state
            .previous_filled_qty(&client_order_id)
            .is_some_and(|qty| !qty.is_zero())
            || !order.filled_qty().is_zero();

        if let Some(report) = rejection.filter(|report| !report.filled_qty.is_zero())
            && self
                .dispatch_state
                .lookup_context(&client_order_id)
                .is_some()
        {
            if dispatch_order_event(&report, &self.dispatch_state, &self.emitter, ts_event)
                == DispatchOutcome::Skip
            {
                return false;
            }
        } else if !self.dispatch_state.insert_filled(client_order_id) {
            log::debug!(
                "Skipping duplicate post rejection for terminal order {client_order_id}: {reason}",
            );
            self.ws_client.remove_cloid_mapping(cloid_hex);
            self.http_client
                .remove_client_order_id_cloid(&client_order_id);
            return false;
        } else if has_fills {
            self.emitter.emit_order_canceled(
                order,
                self.dispatch_state.cached_venue_order_id(&client_order_id),
                ts_event,
                None,
            );
        } else {
            if reason.contains(HYPERLIQUID_BUILDER_FEE_NOT_APPROVED) {
                log::warn!(
                    "Builder fee not approved: complete the one-time 0% builder approval \
                     (signed by the master wallet). See: {HYPERLIQUID_BUILDER_APPROVAL_DOCS_URL}",
                );
            }

            let normalized_reason = reason.to_lowercase();
            let due_post_only = order.is_post_only()
                && (normalized_reason.contains(&HYPERLIQUID_POST_ONLY_WOULD_MATCH.to_lowercase())
                    || normalized_reason
                        .contains("post-only order would have immediately matched"));
            self.emitter.emit_order_rejected(
                order,
                reason,
                ts_event,
                due_post_only,
                self.causation_id,
            );
            let staged_children = self
                .staged_brackets
                .lock()
                .cancel_for_parent(&client_order_id);

            for child in staged_children {
                self.emitter
                    .emit_order_canceled(&child, None, ts_event, self.causation_id);
            }
        }

        let active_sibling = self
            .staged_brackets
            .lock()
            .take_active_sibling(&client_order_id);

        if let Some(sibling) = active_sibling {
            spawn_active_sibling_cancel(
                sibling,
                &self.emitter,
                &self.ws_client,
                &self.http_client,
                &self.dispatch_state,
                &self.task_spawner,
            );
        }

        self.dispatch_state.insert_terminal_cloid(*cloid_hex);
        self.dispatch_state.cleanup_terminal(&client_order_id);
        self.ws_client.remove_cloid_mapping(cloid_hex);
        self.http_client
            .remove_client_order_id_cloid(&client_order_id);

        true
    }

    fn resolve_without_post_rejection(
        &self,
        order: &OrderAny,
        ts_init: UnixNanos,
        cloid_hex: &Ustr,
    ) {
        let client_order_id = order.client_order_id();
        let Some(report) = self.dispatch_state.resolve_submission(&client_order_id) else {
            return;
        };
        let is_terminal = report.order_status.is_closed();
        let outcome = dispatch_order_event(&report, &self.dispatch_state, &self.emitter, ts_init);

        if outcome == DispatchOutcome::External {
            self.emitter.send_order_status_report(report);
        }

        if is_terminal && outcome != DispatchOutcome::Skip {
            if self.dispatch_state.filled_orders.contains(&client_order_id) {
                self.dispatch_state.insert_terminal_cloid(*cloid_hex);
            }

            self.ws_client.remove_cloid_mapping(cloid_hex);
            self.http_client
                .remove_client_order_id_cloid(&client_order_id);
        }
    }
}

/// Routes a single execution report through the two-tier dispatch.
///
/// For tracked orders this emits typed `OrderEventAny` events via the
/// dispatch module; external / untracked orders fall back to the raw report
/// so the engine can reconcile. Cloid-mapping cleanup is handled here so
/// long-running sessions do not leak mapping entries. Returns whether to suppress
/// bracket terminal handling, and any corrective reduce the dispatch queued.
fn handle_execution_report(
    report: ExecutionReport,
    dispatch_state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    pending_filled_cloids: &mut FifoCache<ClientOrderId, 10_000>,
    ts_init: UnixNanos,
) -> (bool, Option<(ClientOrderId, CorrectiveReduce)>) {
    match report {
        ExecutionReport::Order(mut order_report) => {
            let is_filled_marker = matches!(order_report.order_status, OrderStatus::Filled);
            let is_terminal = order_report.order_status.is_closed();
            let client_order_id = order_report.client_order_id;

            let skip_terminal = match (order_report.order_status, order_report.filled_qty.is_zero())
            {
                (OrderStatus::Canceled, _) | (OrderStatus::Rejected, false) => true,
                (OrderStatus::Rejected, true) => {
                    !client_order_id.is_some_and(|id| dispatch_state.submission_pending(&id))
                }
                _ => false,
            };

            let outcome = dispatch_order_event(&order_report, dispatch_state, emitter, ts_init);
            if outcome == DispatchOutcome::External {
                clear_invalid_trigger_price(&mut order_report);
                emitter.send_order_status_report(order_report);
            }

            // Cloid cleanup:
            //
            // * `Skip` (stale cancel leg of a cancel-replace, cancel-before-accept
            //   race, or replay after terminal): leave the mapping intact. The
            //   still-open replacement order depends on it for subsequent events,
            //   and a genuinely terminal replay had its mapping evicted earlier.
            // * `Tracked` + status-only FILLED marker: defer the eviction until
            //   the matching `FillReport` lands so the partial fill preceding it
            //   keeps its client-order-id link.
            // * `Tracked` non-marker terminal and `External` terminal: evict now
            //   so long-running sessions do not leak cloid mappings.
            if let Some(id) = client_order_id
                && is_terminal
            {
                match outcome {
                    DispatchOutcome::Skip => {}
                    DispatchOutcome::Tracked if is_filled_marker => {
                        pending_filled_cloids.add(id);
                    }
                    DispatchOutcome::Tracked | DispatchOutcome::External => {
                        remove_cloid_mapping_for_client_order_id(
                            ws_client,
                            http_client,
                            dispatch_state,
                            &id,
                        );
                    }
                }
            }

            // Hand any queued corrective reduce to the loop to post; this
            // cache-free task cannot rebuild the order spec itself.
            let corrective = client_order_id.and_then(|id| {
                dispatch_state
                    .take_corrective(&id)
                    .map(|corrective| (id, corrective))
            });

            (
                skip_terminal && outcome == DispatchOutcome::Skip,
                corrective,
            )
        }
        ExecutionReport::Fill(fill_report) if fill_report.is_settlement => {
            emitter.send_fill_report(fill_report);
            (false, None)
        }
        ExecutionReport::Fill(fill_report) => {
            let client_order_id = fill_report.client_order_id;

            let outcome = dispatch_order_fill(&fill_report, dispatch_state, emitter, ts_init);

            if outcome == DispatchOutcome::External {
                emitter.send_fill_report(fill_report);
            }

            // An ordinary fill completes the order when dispatch reaches the submitted size.
            // A reduce-only fill can complete at a smaller size after a venue FILLED marker.
            if let Some(id) = client_order_id
                && (outcome == DispatchOutcome::Tracked
                    && dispatch_state.filled_orders.contains(&id)
                    || pending_filled_cloids.contains(&id)
                        && dispatch_state.buffered_fill_count(&id) == 0
                        && dispatch_state
                            .lookup_context(&id)
                            .is_some_and(|ctx| ctx.is_reduce_only))
            {
                pending_filled_cloids.remove(&id);
                remove_cloid_mapping_for_client_order_id(
                    ws_client,
                    http_client,
                    dispatch_state,
                    &id,
                );
            }

            let corrective = client_order_id.and_then(|id| {
                dispatch_state
                    .take_corrective(&id)
                    .map(|corrective| (id, corrective))
            });

            (false, corrective)
        }
    }
}

/// Posts a corrective reduce queued by the cancel-replace promotion.
///
/// Runs on the runtime (not the WS receive loop) so the post does not block
/// event processing. Keeps the re-armed pending-modify marker only while the
/// reduce may still be live (a clean ack, or a transport failure the WS may
/// reconcile); clears it otherwise so a stale marker cannot hold a later real
/// `CANCELED(oid)` as a cancel-before-accept leg. Clears only the reduce's own
/// marker, so a modify of the order still in flight keeps its own.
fn spawn_corrective_reduce(
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    dispatch_state: &Arc<WsDispatchState>,
    client_order_id: ClientOrderId,
    corrective: CorrectiveReduce,
    task_spawner: &TaskSpawner,
) {
    let ws_client = ws_client.clone();
    let http_client = http_client.clone();
    let dispatch_state = dispatch_state.clone();
    let CorrectiveReduce {
        oid,
        generation,
        request,
    } = corrective;

    if let Err(e) = task_spawner.spawn(async move {
        let action = HyperliquidExchangeAction::Modify {
            modify: HyperliquidExchangeModifyOrderRequest {
                oid: oid.into(),
                order: request,
            },
        };

        let keep_marker = match ws_client.post_action_exec(&http_client, &action).await {
            Ok(resp) if resp.is_ok() && extract_inner_error(&resp).is_none() => {
                log::debug!("Corrective reduce acknowledged for {client_order_id} on oid {oid}");
                true
            }
            Ok(resp) => {
                let reason =
                    extract_inner_error(&resp).unwrap_or_else(|| extract_error_message(&resp));
                log::warn!(
                    "Corrective reduce rejected for {client_order_id} on oid {oid}: {reason}"
                );
                false
            }
            Err(e) if e.is_transport_error() => {
                log::warn!(
                    "Corrective reduce transport failure for {client_order_id} on oid {oid}: \
                     {e}; awaiting WS reconciliation",
                );
                true
            }
            Err(e) => {
                log::warn!("Corrective reduce failed for {client_order_id} on oid {oid}: {e}");
                false
            }
        };

        if !keep_marker {
            dispatch_state.clear_modify_generation(&client_order_id, generation);
        }
    }) {
        log::warn!("Skipping Hyperliquid corrective reduce after shutdown began: {e}");
    }
}

fn remove_cloid_mapping_for_client_order_id(
    ws_client: &HyperliquidWebSocketClient,
    http_client: &HyperliquidHttpClient,
    dispatch_state: &WsDispatchState,
    client_order_id: &ClientOrderId,
) {
    let terminal = dispatch_state.filled_orders.contains(client_order_id);
    let generated_cloid = Cloid::from_client_order_id(*client_order_id);

    if let Some(cloid) = http_client.remove_client_order_id_cloid(client_order_id) {
        if terminal {
            dispatch_state.insert_terminal_cloid(Ustr::from(&cloid.to_hex()));
        }

        ws_client.remove_cloid_mapping(&Ustr::from(&cloid.to_hex()));
        if cloid == generated_cloid {
            return;
        }
    }

    if terminal {
        dispatch_state.insert_terminal_cloid(Ustr::from(&generated_cloid.to_hex()));
    }

    ws_client.remove_cloid_mapping(&Ustr::from(&generated_cloid.to_hex()));
}

use crate::common::parse::determine_order_list_grouping;

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        sync::Arc,
        time::Duration,
    };

    use alloy::signers::local::PrivateKeySigner;
    use axum::{
        Json, Router,
        extract::{
            State,
            ws::{Message, WebSocketUpgrade},
        },
        response::Response,
        routing::{get, post},
    };
    use futures_util::{FutureExt, StreamExt};
    use nautilus_common::{
        cache::Cache,
        clock::VirtualClock,
        live::runner::replace_exec_event_sender,
        messages::{
            ExecutionEvent, ExecutionReport as EngineExecutionReport,
            execution::{
                GenerateFillReports, GenerateOrderStatusReport, GenerateOrderStatusReports,
            },
        },
        msgbus::{publish_instrument, switchboard::get_instrument_topic},
        testing::wait_until_async,
    };
    use nautilus_core::{
        DurationNanos, UUID4, UnixNanos,
        string::secret::SecretString,
        time::{AtomicTime, get_atomic_clock_realtime},
    };
    use nautilus_execution::engine::ExecutionEngine;
    use nautilus_live::{
        ExecutionEventEmitter,
        execution::{
            context::{OrderContext, OrderIdentity},
            failure::CommandFailure,
        },
        task::TaskGroup,
    };
    use nautilus_model::{
        accounts::{AccountAny, MarginAccount},
        enums::{
            AccountType, ContingencyType, LiquiditySide, OmsType, OrderSide, OrderStatus,
            OrderType, TimeInForce, TriggerType,
        },
        events::{
            AccountState, OrderEventAny, OrderPendingCancel, OrderPendingUpdate,
            order::spec::{OrderAcceptedSpec, OrderFillVoidedSpec, OrderSubmittedSpec},
        },
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, TraderId,
            VenueOrderId,
        },
        instruments::{CryptoPerpetual, Instrument, InstrumentAny},
        orders::{Order, OrderAny, limit::LimitOrder, stop_market::StopMarketOrder},
        reports::{FillReport, OrderStatusReport},
        types::{AccountBalance, Currency, Money, Price, Quantity},
    };
    use nautilus_network::{RECONNECTED, websocket::TransportBackend};
    use rstest::rstest;
    use rust_decimal::Decimal;
    use serde_json::{Value, json};
    use ustr::Ustr;
    use zeroize::Zeroizing;

    use super::{
        CancelEntry, ExecutionClient, ExecutionClientCore, ExecutionReport, FifoCache,
        HyperliquidExecutionClient, HyperliquidExecutionClientConfig, HyperliquidHttpClient,
        HyperliquidWebSocketClient, INSTRUMENT_REFRESH_INTERVAL, PostRejectionRoute,
        StagedBracketChild, StagedBracketState, WsDispatchState, attach_known_client_order_id,
        build_ouo_resize_request, can_fast_cancel_order, classify_post_failure,
        determine_order_list_grouping, handle_execution_report, reconnect_reports_from_history,
        register_order_context_into, resolve_order_legs, run_scheduled_cancel_refresh,
        split_fast_cancel_requests, ts_venue, validate_order_for_hyperliquid,
        validate_query_order_fills,
    };
    use crate::{
        common::{
            consts::{HYPERLIQUID_CLIENT_ID, HYPERLIQUID_VENUE},
            enums::{HyperliquidEnvironment, HyperliquidProductType},
            parse::make_fill_trade_id,
            testing::load_test_data,
        },
        http::{
            models::{
                Cloid, HyperliquidExchangeAction, HyperliquidExchangeCancelOrderRequest,
                HyperliquidExchangeGrouping, HyperliquidExchangeLimitParams,
                HyperliquidExchangeOrderKind, HyperliquidExchangePlaceOrderRequest,
                HyperliquidExchangeTif, HyperliquidFill, HyperliquidOrderStatusEntry, PerpMeta,
            },
            parse::{create_instrument_from_def, parse_perp_instruments},
        },
        websocket::{
            client::tests::end_transport,
            handler::tests::{capture_logs, captured_logs},
        },
    };

    const TEST_INSTRUMENT_ID: &str = "BTC-USD-PERP.HYPERLIQUID";
    const RECOVERED_ORDER: &str = "O-RECOVERED";
    const BOOTSTRAP_DELAY: DurationNanos = DurationNanos::from_secs(60);

    #[rstest]
    #[case::disconnect(false)]
    #[case::stop(true)]
    #[tokio::test]
    async fn scheduled_cancel_refresh_skips_outage_and_continues_after_failure(#[case] stop: bool) {
        let upgrades = Arc::new(tokio::sync::Semaphore::new(1));
        let (attempted, mut handshakes) = tokio::sync::mpsc::unbounded_channel();
        let permits = Arc::clone(&upgrades);
        let app = Router::new().route(
            "/ws",
            get(move |upgrade: WebSocketUpgrade| {
                let permits = Arc::clone(&permits);
                let attempted = attempted.clone();
                async move {
                    attempted.send(()).unwrap();
                    permits.acquire().await.unwrap().forget();
                    upgrade.on_upgrade(|mut socket| async move {
                        while let Some(Ok(_)) = socket.next().await {}
                    })
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut client = make_execution_client();

        client.ws_client = HyperliquidWebSocketClient::new(
            Some(format!("ws://{addr}/ws")),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );

        client.ws_client.connect().await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), handshakes.recv())
                .await
                .unwrap(),
            Some(())
        );
        assert!(client.ws_client.request_reconnect());
        tokio::time::timeout(Duration::from_secs(5), handshakes.recv())
            .await
            .unwrap()
            .expect("the venue received the reconnect handshake");
        assert!(!client.ws_client.is_active());

        client.core.set_started();
        client.core.set_session_established();
        let cancellation = client.session_tasks.cancellation_token();
        let ws_client = client.ws_client.clone();
        let (attempts, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let interval = Duration::from_secs(5);
        let attempt = Cell::new(0);

        tokio::time::pause();

        let refresh = run_scheduled_cancel_refresh(interval, &cancellation, &ws_client, || async {
            let current = attempt.get() + 1;
            attempt.set(current);
            attempts.send(current).unwrap();
            if current == 1 {
                anyhow::bail!("simulated refresh failure");
            }

            Ok(())
        });

        let drive = async {
            let outage =
                tokio::time::timeout(interval + Duration::from_millis(1), observed.recv()).await;
            assert!(outage.is_err(), "refresh ran during the outage: {outage:?}");

            tokio::time::resume();
            upgrades.add_permits(1);
            wait_until_async(|| async { ws_client.is_active() }, Duration::from_secs(5)).await;
            tokio::time::pause();

            assert_eq!(observed.recv().await, Some(1));
            assert_eq!(observed.recv().await, Some(2));

            tokio::time::resume();

            if stop {
                client.stop().unwrap();
            } else {
                client.disconnect().await.unwrap();
            }

            tokio::time::pause();
            let after_stop = tokio::time::timeout(interval, observed.recv()).await;
            assert!(
                after_stop.is_err(),
                "refresh ran after shutdown: {after_stop:?}"
            );
            tokio::time::resume();
        };

        tokio::time::timeout(interval * 5, async { tokio::join!(biased; refresh, drive) })
            .await
            .unwrap();
        server.abort();
    }

    fn test_emitter() -> (
        ExecutionEventEmitter,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let clock = get_atomic_clock_realtime();
        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TESTER-001"),
            AccountId::from("HYPERLIQUID-001"),
            AccountType::Margin,
            None,
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(tx);
        (emitter, rx)
    }

    fn drain_events(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) -> Vec<ExecutionEvent> {
        let mut out = Vec::new();
        while let Ok(e) = rx.try_recv() {
            out.push(e);
        }
        out
    }

    fn make_ws_client() -> HyperliquidWebSocketClient {
        // `HyperliquidWebSocketClient::new` does not connect, so this is a
        // cheap unit-test shim that still exercises the real `cloid_cache`
        // mapping APIs used by `handle_execution_report`.
        HyperliquidWebSocketClient::new(
            Some("wss://test.invalid".to_string()),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        )
    }

    fn make_http_client() -> HyperliquidHttpClient {
        HyperliquidHttpClient::new(HyperliquidEnvironment::Testnet, 1, None).unwrap()
    }

    fn make_execution_client() -> HyperliquidExecutionClient {
        let wallet = PrivateKeySigner::random();
        let key = Zeroizing::new(format!("{:#x}", wallet.to_bytes()));
        let core = ExecutionClientCore::new(
            TraderId::from("TESTER-001"),
            *HYPERLIQUID_CLIENT_ID,
            *HYPERLIQUID_VENUE,
            OmsType::Netting,
            AccountId::from("HYPERLIQUID-001"),
            AccountType::Margin,
            None,
            Rc::new(RefCell::new(Cache::default())),
        );
        let config = HyperliquidExecutionClientConfig::builder()
            .private_key(SecretString::from(key.to_string()))
            .environment(HyperliquidEnvironment::Testnet)
            .build();

        HyperliquidExecutionClient::new(core, config).unwrap()
    }

    // Matches the order built by `limit_order_with_flags` so registration
    // tests can assert the stored context by equality.
    fn test_context(client_order_id: ClientOrderId) -> OrderContext {
        OrderContext {
            identity: OrderIdentity {
                client_order_id,
                strategy_id: StrategyId::from("S-001"),
                instrument_id: InstrumentId::from(TEST_INSTRUMENT_ID),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
            },
            quantity: Quantity::from("0.0001"),
            price: Some(Price::from("56730.0")),
            trigger_price: None,
            trigger_type: None,
            time_in_force: TimeInForce::Gtc,
            is_post_only: false,
            is_reduce_only: false,
            is_quote_quantity: false,
        }
    }

    #[rstest]
    fn test_on_instrument_defers_caching_until_bootstrap() {
        let mut client = make_execution_client();
        let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
        let defs = parse_perp_instruments(&meta, 0).unwrap();

        for def in &defs {
            let instrument = create_instrument_from_def(def, UnixNanos::from(123)).unwrap();
            client.on_instrument(instrument);
        }

        for def in &defs {
            assert_eq!(
                client.http_client.get_asset_index(def.symbol.as_str()),
                None
            );
            assert_eq!(
                client.http_client.get_price_precision(def.symbol.as_str()),
                None
            );
        }

        assert!(client.ws_client.instruments_cache().is_empty());
    }

    #[tokio::test]
    async fn test_perp_dex_validation_failure_preserves_instrument_subscription() {
        let app = Router::new().route("/info", post(|| async { Json(json!([null])) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut client = make_execution_client();
        client
            .http_client
            .set_base_info_url(format!("http://{address}/info"));
        client
            .http_client
            .set_base_exchange_url(format!("http://{address}/exchange"));
        client
            .http_client
            .set_perp_dexes(Some(&["xyz".to_owned()]))
            .unwrap();

        client.ws_client = HyperliquidWebSocketClient::new(
            Some(format!("ws://{address}/ws")),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );

        let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
        let defs = parse_perp_instruments(&meta, 0).unwrap();
        let instrument = create_instrument_from_def(&defs[0], UnixNanos::default()).unwrap();
        let topic = get_instrument_topic(instrument.id());

        for _ in 0..2 {
            let error = client.connect().await.unwrap_err();
            assert_eq!(
                error.to_string(),
                "Unknown Hyperliquid builder dex \"xyz\" in execution perp_dexes. Names are case-sensitive",
            );
        }

        assert!(client.pending_tasks.is_open() && client.pending_tasks.is_empty());
        assert!(client.session_tasks.is_open() && client.session_tasks.is_empty());
        assert!(!client.ws_client.is_active());
        publish_instrument(topic, &instrument);
        assert_eq!(
            client.instruments_pending.borrow().as_deref(),
            Some(std::slice::from_ref(&instrument)),
        );

        client.stop().unwrap();
        client.disconnect().await.unwrap();
        publish_instrument(topic, &instrument);
        assert_eq!(
            client.instruments_pending.borrow().as_deref(),
            Some(std::slice::from_ref(&instrument)),
        );
        server.abort();
    }

    #[rstest]
    #[case::healthy(false, None)]
    #[case::invalid_collateral(false, Some("failed to resolve perp collateral currency"))]
    #[case::no_metadata(true, Some("no usable metadata"))]
    #[tokio::test]
    async fn test_bootstrap_merges_buffered_instruments(
        #[values(false, true)] empty_universe: bool,
        #[case] reject_metadata: bool,
        #[case] initial_error: Option<&str>,
    ) {
        let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
        let buffered_meta: PerpMeta = serde_json::from_value(json!({"universe": [
            {"name": "NEW", "szDecimals": 3, "maxLeverage": 10},
            {"name": "BTC", "szDecimals": 4, "maxLeverage": 20},
        ]}))
        .unwrap();
        let mut buffered_defs = parse_perp_instruments(&buffered_meta, 0).unwrap();
        buffered_defs[0].asset_index = 42;
        buffered_defs[1].asset_index = 73;
        let buffered: Vec<_> = buffered_defs
            .iter()
            .map(|def| create_instrument_from_def(def, UnixNanos::from(123)).unwrap())
            .collect();
        let failing = Arc::new(std::sync::atomic::AtomicBool::new(initial_error.is_some()));
        let failing_request = failing.clone();
        let app = Router::new().route(
            "/info",
            post(move |Json(request): Json<Value>| {
                let failing = failing_request.clone();
                let meta = serde_json::to_value(&meta).unwrap();

                async move {
                    if reject_metadata && failing.load(std::sync::atomic::Ordering::Relaxed) {
                        return Json(Value::Null);
                    }

                    Json(match request["type"].as_str().unwrap() {
                        "spotMeta" => json!({"universe": [], "tokens": []}),
                        "allPerpMetas" if failing.load(std::sync::atomic::Ordering::Relaxed) => {
                            json!([{"universe": [], "collateralToken": 999}])
                        }
                        "allPerpMetas" if empty_universe => json!([{"universe": []}]),
                        "allPerpMetas" => json!([meta]),
                        _ => json!([]),
                    })
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut client = make_execution_client();
        client
            .http_client
            .set_base_info_url(format!("http://{address}/info"));
        client.subscribe_instruments();
        let refreshed =
            create_instrument_from_def(&buffered_defs[0], UnixNanos::from(456)).unwrap();
        client.on_instrument(refreshed.clone());
        client.on_instrument(buffered[0].clone());
        client.on_instrument(buffered[1].clone());
        if let Some(reason) = initial_error {
            let error = client
                .ensure_instruments_initialized_async()
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "failed to request Hyperliquid instruments"
            );
            assert!(format!("{error:#}").contains(reason));
            assert_eq!(
                client.instruments_pending.borrow().as_ref().unwrap().len(),
                3
            );
            assert!(client.ws_client.instruments_cache().is_empty());

            if reject_metadata {
                client.stop().unwrap();
                client.subscribe_instruments();
            }

            failing.store(false, std::sync::atomic::Ordering::Relaxed);
        }

        client.ensure_instruments_initialized_async().await.unwrap();

        let (btc_asset_index, btc_price_precision, btc_size_precision) = if empty_universe {
            (73, 2, 4)
        } else {
            (0, 1, 5)
        };

        let cache = client.ws_client.instruments_cache();
        let snapshot = cache.load();
        let btc = snapshot.get(&Ustr::from("BTC")).unwrap();

        assert!(client.instruments_pending.borrow().is_none());
        assert_eq!(snapshot.len(), if empty_universe { 2 } else { 4 });
        assert_eq!(client.http_client.get_asset_index("NEW-USD-PERP"), Some(42));
        assert_eq!(
            client.http_client.get_price_precision("NEW-USD-PERP"),
            Some(3)
        );
        assert_eq!(
            serde_json::to_value(snapshot.get(&Ustr::from("NEW")).unwrap()).unwrap(),
            serde_json::to_value(refreshed).unwrap()
        );
        assert_eq!(
            client.http_client.get_asset_index("BTC-USD-PERP"),
            Some(btc_asset_index)
        );
        assert_eq!(
            client.http_client.get_price_precision("BTC-USD-PERP"),
            Some(btc_price_precision)
        );
        assert_eq!(btc.price_precision(), btc_price_precision);
        assert_eq!(btc.size_precision(), btc_size_precision);
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_partial_restart_keeps_newer_private_instrument_definition() {
        let stage = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let state = Arc::clone(&stage);
        let app = Router::new().route(
            "/info",
            post(move |Json(request): Json<Value>| {
                let stage = state.load(std::sync::atomic::Ordering::Relaxed);

                async move {
                    let meta: Value = load_test_data("http_meta_perp_sample.json");
                    Json(match request["type"].as_str().unwrap() {
                        "spotMeta" => json!({"universe": [], "tokens": []}),
                        "allPerpMetas" if stage == 0 => json!([meta]),
                        "allPerpMetas" if stage == 1 => json!([meta, {"universe": [
                            {"name": "xyz:NEW", "szDecimals": 3, "maxLeverage": 10},
                        ]}]),
                        "allPerpMetas" => Value::Null,
                        "meta" => meta,
                        _ => json!([]),
                    })
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut client = make_execution_client();
        client
            .http_client
            .set_base_info_url(format!("http://{address}/info"));
        client.subscribe_instruments();
        client.ensure_instruments_initialized_async().await.unwrap();

        let older_meta: PerpMeta = serde_json::from_value(json!({"universe": [
            {"name": "xyz:NEW", "szDecimals": 2, "maxLeverage": 10},
        ]}))
        .unwrap();
        let older_defs = parse_perp_instruments(&older_meta, 120_000).unwrap();
        let older = create_instrument_from_def(&older_defs[0], client.clock.get_time_ns()).unwrap();

        stage.store(1, std::sync::atomic::Ordering::Relaxed);
        HyperliquidExecutionClient::refresh_instruments(&client.http_client, &client.ws_client)
            .await
            .unwrap();
        client.stop().unwrap();
        client.subscribe_instruments();
        client.on_instrument(older.clone());

        let report_client = client.report_client().unwrap();
        assert_eq!(
            report_client
                .http_client
                .get_asset_index(older.symbol().as_str()),
            Some(110_000),
        );

        stage.store(2, std::sync::atomic::Ordering::Relaxed);
        client.ensure_instruments_initialized_async().await.unwrap();
        client.on_instrument(older.clone());

        let current = client.ws_client.get_instrument(&older.id()).unwrap();
        assert_eq!(current.size_precision(), 3);
        assert_eq!(
            client
                .http_client
                .get_asset_index(current.symbol().as_str()),
            Some(110_000),
        );
        assert_eq!(client.http_client.get_asset_index("BTC-USD-PERP"), Some(0));
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_execution_refresh_loads_new_market_without_data_publication() {
        let listed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let state = Arc::clone(&listed);
        let app = Router::new().route(
            "/info",
            post(move |Json(request): Json<Value>| {
                let listed = state.load(std::sync::atomic::Ordering::Relaxed);

                async move {
                    Json(match request["type"].as_str().unwrap() {
                        "spotMeta" => json!({"universe": [], "tokens": []}),
                        "allPerpMetas" => {
                            let mut meta: Value = load_test_data("http_meta_perp_sample.json");
                            if listed {
                                meta["universe"].as_array_mut().unwrap().push(
                                    json!({"name": "NEW", "szDecimals": 3, "maxLeverage": 5}),
                                );
                            }

                            json!([meta])
                        }
                        "userFills" => {
                            let mut fill = btc_user_fill(
                                101,
                                "0xabc",
                                1_700_000_000_000,
                                "0x0000000000000000000000000000000a",
                            );
                            fill.coin = Ustr::from("NEW");
                            json!([fill])
                        }
                        _ => json!([]),
                    })
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut client = make_execution_client();
        client
            .http_client
            .set_base_info_url(format!("http://{address}/info"));
        client.ensure_instruments_initialized_async().await.unwrap();
        let account = client.get_account_address().unwrap();
        let instrument_id = InstrumentId::from("NEW-USD-PERP.HYPERLIQUID");
        assert!(client.ws_client.get_instrument(&instrument_id).is_none());
        assert!(
            client
                .http_client
                .request_fill_reports(&account, None)
                .await
                .unwrap_err()
                .to_string()
                .contains("Fill snapshot incomplete")
        );

        let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
        let mut defs = parse_perp_instruments(&meta, 0).unwrap();
        defs[0].asset_index = 99;
        let stale_btc = create_instrument_from_def(&defs[0], client.clock.get_time_ns()).unwrap();
        let btc_id = stale_btc.id();
        let ws_btc_ts = client.ws_client.get_instrument(&btc_id).unwrap().ts_init();

        listed.store(true, std::sync::atomic::Ordering::Relaxed);
        tokio::time::pause();

        let refresh = tokio::spawn(client.instrument_refresh());
        tokio::task::yield_now().await;
        tokio::time::advance(INSTRUMENT_REFRESH_INTERVAL).await;
        tokio::time::resume();
        wait_until_async(
            || async { client.ws_client.get_instrument(&instrument_id).is_some() },
            Duration::from_secs(5),
        )
        .await;

        client.on_instrument(stale_btc);
        let reports = client
            .http_client
            .request_fill_reports(&account, None)
            .await
            .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].instrument_id, instrument_id);
        assert_eq!(reports[0].venue_order_id, VenueOrderId::from("101"));
        assert_eq!(reports[0].last_qty.as_decimal(), Decimal::new(1, 3));
        assert_eq!(reports[0].last_px.as_decimal(), Decimal::from(100_000));
        assert_eq!(client.http_client.get_asset_index("NEW-USD-PERP"), Some(3));
        assert_eq!(client.http_client.get_asset_index("BTC-USD-PERP"), Some(0));
        assert_eq!(
            client.ws_client.get_instrument(&btc_id).unwrap().ts_init(),
            ws_btc_ts,
        );
        client.session_tasks.abort();
        tokio::time::timeout(Duration::from_secs(5), refresh)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires explicit live testnet bootstrap validation"]
    async fn test_live_testnet_execution_bootstrap() {
        let source = HyperliquidHttpClient::new(HyperliquidEnvironment::Testnet, 30, None).unwrap();
        let mut client = make_execution_client();
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::set_exec_event_sender(sender);
        client.start().unwrap();

        let result = tokio::time::timeout(Duration::from_secs(60), async {
            let instruments = source.request_instruments().await.unwrap();
            assert!(!instruments.is_empty());
            let count = instruments.len();
            for instrument in &instruments {
                client.on_instrument(instrument.clone());
            }

            assert!(client.ws_client.instruments_cache().is_empty());

            let mass = client.generate_mass_status(None).await.unwrap().unwrap();
            assert!(mass.reports_complete());
            assert!(mass.order_reports().is_empty());
            assert!(mass.fill_reports().is_empty());
            assert!(mass.position_reports().is_empty());

            let started = std::time::Instant::now();
            client.ensure_instruments_initialized_async().await.unwrap();
            client.start_ws_stream().await.unwrap();
            let btc_asset_index = client.http_client.get_asset_index("BTC-USD-PERP").unwrap();
            let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
            let mut defs = parse_perp_instruments(&meta, 0).unwrap();
            defs[0].asset_index = btc_asset_index + 1;
            let stale_btc =
                create_instrument_from_def(&defs[0], client.clock.get_time_ns()).unwrap();
            HyperliquidExecutionClient::refresh_instruments(&client.http_client, &client.ws_client)
                .await
                .unwrap();
            client.on_instrument(stale_btc);
            assert_eq!(
                client.http_client.get_asset_index("BTC-USD-PERP"),
                Some(btc_asset_index),
            );
            let cache = client.ws_client.instruments_cache();
            let snapshot = cache.load();
            for instrument in &instruments {
                let cached = snapshot.get(&instrument.raw_symbol().inner()).unwrap();
                assert_eq!(cached.id(), instrument.id());
                assert_eq!(
                    client
                        .http_client
                        .get_price_precision(cached.symbol().as_str()),
                    Some(cached.price_precision()),
                );
            }

            let btc = snapshot.get(&Ustr::from("BTC")).unwrap();
            let mut fill = btc_user_fill(
                101,
                "0xabc",
                1_700_000_000_000,
                "0x0000000000000000000000000000000a",
            );
            fill.sz = btc.size_increment().as_decimal();
            let parsed = client
                .http_client
                .fill_reports_from_response(vec![fill.clone()], None)
                .unwrap();
            let ws_fill = serde_json::from_value(serde_json::to_value(&fill).unwrap()).unwrap();
            let report = crate::websocket::parse::parse_ws_fill_report(
                &ws_fill,
                btc,
                client.core.account_id,
                client.clock.get_time_ns(),
            )
            .unwrap();

            assert!(client.instruments_pending.borrow().is_none());
            assert!(client.ws_client.is_active());
            assert!(parsed.complete);
            assert_eq!(parsed.reports.len(), 1);
            assert_eq!(parsed.reports[0].instrument_id, btc.id());
            assert_eq!(report.instrument_id, btc.id());
            assert_eq!(report.last_qty, btc.size_increment());
            assert_eq!(parsed.reports[0].last_qty, report.last_qty);
            assert_eq!(parsed.reports[0].last_px, report.last_px);
            println!(
                "Testnet: {count} instruments, fills parsed, elapsed={:?}",
                started.elapsed()
            );
        })
        .await;

        client.disconnect().await.unwrap();
        result.expect("live testnet bootstrap must complete within 60 seconds");
    }

    #[rstest]
    fn test_on_instrument_registers_asset_index_for_a_new_market() {
        let mut client = make_execution_client();
        client.instruments_pending.take();
        client.subscribe_instruments();
        let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
        let defs = parse_perp_instruments(&meta, 0).unwrap();
        let def = &defs[1];
        let instrument = create_instrument_from_def(def, UnixNanos::default()).unwrap();

        assert_eq!(
            client.http_client.get_asset_index(def.symbol.as_str()),
            None
        );
        publish_instrument(get_instrument_topic(instrument.id()), &instrument);
        assert_eq!(
            client.http_client.get_asset_index(def.symbol.as_str()),
            Some(def.asset_index),
        );

        client.stop().unwrap();
        let other = &defs[0];
        let instrument = create_instrument_from_def(other, UnixNanos::default()).unwrap();
        let topic = get_instrument_topic(instrument.id());
        publish_instrument(topic, &instrument);
        assert_eq!(
            client.http_client.get_asset_index(other.symbol.as_str()),
            None
        );

        client.subscribe_instruments();
        publish_instrument(topic, &instrument);
        assert_eq!(
            client.instruments_pending.borrow().as_deref(),
            Some(std::slice::from_ref(&instrument)),
        );
    }

    #[rstest]
    fn test_on_instrument_replaces_asset_index_and_precision() {
        let mut client = make_execution_client();
        client.instruments_pending.take();
        let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
        let mut defs = parse_perp_instruments(&meta, 0).unwrap();
        let def = &mut defs[0];
        let original = create_instrument_from_def(def, UnixNanos::from(1)).unwrap();
        client.on_instrument(original.clone());
        let cache = client.ws_client.instruments_cache();
        let previous = cache.load();

        def.asset_index = 73;
        def.price_decimals = 3;
        def.tick_size = Decimal::new(1, 3);
        def.size_decimals = 4;
        def.lot_size = Decimal::new(1, 4);
        let refreshed = create_instrument_from_def(def, UnixNanos::from(2)).unwrap();
        client.on_instrument(refreshed.clone());

        assert_eq!(
            client.http_client.get_asset_index(def.symbol.as_str()),
            Some(73)
        );
        assert_eq!(
            client.http_client.get_price_precision(def.symbol.as_str()),
            Some(3)
        );
        assert_eq!(
            serde_json::to_value(previous.get(&def.raw_symbol).unwrap()).unwrap(),
            serde_json::to_value(original).unwrap(),
        );
        assert_eq!(
            serde_json::to_value(cache.load().get(&def.raw_symbol).unwrap()).unwrap(),
            serde_json::to_value(refreshed).unwrap(),
        );
    }

    #[rstest]
    fn oid_query_attaches_the_known_client_order_id() {
        let mut report = make_status_report(None, "55030848197", OrderStatus::Accepted);
        let client_order_id = ClientOrderId::new("O-ATTACH-001");

        attach_known_client_order_id(&mut report, client_order_id);

        assert_eq!(report.client_order_id, Some(client_order_id));
        assert_eq!(report.venue_order_id, VenueOrderId::new("55030848197"));
        assert_eq!(report.order_status, OrderStatus::Accepted);
    }

    #[rstest]
    fn oid_query_keeps_the_api_reported_client_order_id() {
        let mut report = make_status_report(
            Some("0x72a3c2f2de33c2c74640ad7f8d11ed74"),
            "222222",
            OrderStatus::Canceled,
        );
        let client_order_id = ClientOrderId::new("O-20240101-000002");

        attach_known_client_order_id(&mut report, client_order_id);

        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::new("0x72a3c2f2de33c2c74640ad7f8d11ed74"))
        );
        assert_eq!(report.venue_order_id, VenueOrderId::new("222222"));
        assert_eq!(report.order_status, OrderStatus::Canceled);
    }

    fn make_status_report(
        client_order_id: Option<&str>,
        venue_order_id: &str,
        status: OrderStatus,
    ) -> OrderStatusReport {
        make_status_report_with_quantity(
            client_order_id,
            venue_order_id,
            status,
            Quantity::from("0.0001"),
        )
    }

    #[rstest]
    #[case::account(true)]
    #[case::client(false)]
    fn test_query_order_fill_validation_rejects_linkage(#[case] wrong_account: bool) {
        let context = test_context(ClientOrderId::from("O-QUERY"));
        let mut report = make_status_report(Some("O-QUERY"), "100", OrderStatus::Filled);
        report.filled_qty = context.quantity;
        let mut fill = make_fill_report(Some("O-QUERY"), "100", "TRADE-QUERY");
        if wrong_account {
            fill.account_id = AccountId::from("HYPERLIQUID-OTHER");
        } else {
            fill.client_order_id = Some(ClientOrderId::from("OTHER-ORDER"));
        }

        assert_eq!(
            validate_query_order_fills(vec![fill], &report, &context)
                .unwrap_err()
                .to_string(),
            "fill identity or quantity mismatch for venue order 100"
        );
    }

    fn make_status_report_with_quantity(
        client_order_id: Option<&str>,
        venue_order_id: &str,
        status: OrderStatus,
        quantity: Quantity,
    ) -> OrderStatusReport {
        OrderStatusReport::new(
            AccountId::from("HYPERLIQUID-001"),
            InstrumentId::from(TEST_INSTRUMENT_ID),
            client_order_id.map(ClientOrderId::new),
            VenueOrderId::new(venue_order_id),
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            status,
            quantity,
            Quantity::from("0"),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            Some(UUID4::new()),
        )
        .with_price(Price::from("56730.0"))
    }

    fn make_fill_report(
        client_order_id: Option<&str>,
        venue_order_id: &str,
        trade_id: &str,
    ) -> FillReport {
        make_fill_report_with_qty(
            client_order_id,
            venue_order_id,
            trade_id,
            Quantity::from("0.0001"),
        )
    }

    fn make_fill_report_with_qty(
        client_order_id: Option<&str>,
        venue_order_id: &str,
        trade_id: &str,
        last_qty: Quantity,
    ) -> FillReport {
        FillReport::new(
            AccountId::from("HYPERLIQUID-001"),
            InstrumentId::from(TEST_INSTRUMENT_ID),
            VenueOrderId::new(venue_order_id),
            TradeId::new(trade_id),
            OrderSide::Buy,
            last_qty,
            Price::from("56730.0"),
            Money::new(0.0, Currency::USD()),
            LiquiditySide::Taker,
            client_order_id.map(ClientOrderId::new),
            None,
            UnixNanos::default(),
            UnixNanos::default(),
            Some(UUID4::new()),
        )
    }

    fn cloid_for(id: &str) -> Ustr {
        let cloid = Cloid::from_client_order_id(ClientOrderId::from(id));
        Ustr::from(&cloid.to_hex())
    }

    fn limit_order(
        id: &str,
        reduce_only: bool,
        contingency: Option<ContingencyType>,
        linked_ids: Option<Vec<&str>>,
        parent_id: Option<&str>,
    ) -> OrderAny {
        OrderAny::Limit(LimitOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"),
            ClientOrderId::from(id),
            OrderSide::Buy,
            Quantity::from(1),
            Price::from("3000.00"),
            TimeInForce::Gtc,
            None,  // expire_time
            false, // post_only
            reduce_only,
            false, // quote_quantity
            None,  // display_qty
            None,  // emulation_trigger
            None,  // trigger_instrument_id
            contingency,
            None, // order_list_id
            linked_ids.map(|ids| ids.into_iter().map(ClientOrderId::from).collect()),
            parent_id.map(ClientOrderId::from),
            None, // exec_algorithm_id
            None, // exec_algorithm_params
            None, // exec_spawn_id
            None, // tags
            UUID4::new(),
            UnixNanos::default(),
        ))
    }

    fn stop_order(
        id: &str,
        reduce_only: bool,
        contingency: Option<ContingencyType>,
        linked_ids: Option<Vec<&str>>,
        parent_id: Option<&str>,
    ) -> OrderAny {
        OrderAny::StopMarket(StopMarketOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"),
            ClientOrderId::from(id),
            OrderSide::Sell,
            Quantity::from(1),
            Price::from("2800.00"),
            TriggerType::LastPrice,
            TimeInForce::Gtc,
            None, // expire_time
            reduce_only,
            false, // quote_quantity
            None,  // display_qty
            None,  // emulation_trigger
            None,  // trigger_instrument_id
            contingency,
            None, // order_list_id
            linked_ids.map(|ids| ids.into_iter().map(ClientOrderId::from).collect()),
            parent_id.map(ClientOrderId::from),
            None, // exec_algorithm_id
            None, // exec_algorithm_params
            None, // exec_spawn_id
            None, // tags
            UUID4::new(),
            UnixNanos::default(),
        ))
    }

    fn staged_child(id: &str, sibling_id: &str) -> StagedBracketChild {
        StagedBracketChild {
            order: limit_order(
                id,
                true,
                Some(ContingencyType::Ouo),
                Some(vec![sibling_id]),
                Some("O-PARENT"),
            ),
            request: HyperliquidExchangePlaceOrderRequest {
                asset: 4,
                is_buy: false,
                price: Decimal::from(3_000),
                size: Decimal::ONE,
                reduce_only: true,
                kind: HyperliquidExchangeOrderKind::Limit {
                    limit: HyperliquidExchangeLimitParams {
                        tif: HyperliquidExchangeTif::Gtc,
                    },
                },
                cloid: Some(Cloid::from_client_order_id(ClientOrderId::from(id))),
            },
            slippage_bps: 50,
        }
    }

    #[rstest]
    fn test_held_slippage_requires_matching_order_initialization() {
        let parent_id = ClientOrderId::from("O-PARENT");
        let mut held = staged_child("O-CHILD-1", "O-CHILD-2");
        held.slippage_bps = 37;
        let original = held.order.clone();
        let reused = staged_child("O-CHILD-1", "O-CHILD-2").order;
        let mut state = StagedBracketState::default();
        state.stage(parent_id, vec![held]);

        assert_eq!(state.held_slippage_bps(&parent_id, &original), Some(37));
        assert_eq!(state.held_slippage_bps(&parent_id, &reused), None);
    }

    #[rstest]
    fn test_staged_child_activation_links_restored_active_sibling() {
        let parent_id = ClientOrderId::from("O-BRACKET-P");
        let take_profit_id = ClientOrderId::from("O-BRACKET-TP");
        let stop_loss_id = ClientOrderId::from("O-BRACKET-SL");
        let mut state = StagedBracketState::default();
        state.stage(
            parent_id,
            vec![staged_child("O-BRACKET-TP", "O-BRACKET-SL")],
        );
        state.restore_active(&[staged_child("O-BRACKET-SL", "O-BRACKET-TP")]);

        state.activate(&parent_id).unwrap();

        let sibling_id = |id| {
            state
                .active_sibling(id)
                .map(|sibling| sibling.order.client_order_id())
        };

        assert_eq!(sibling_id(&take_profit_id), Some(stop_loss_id));
        assert_eq!(sibling_id(&stop_loss_id), Some(take_profit_id));
    }

    #[rstest]
    fn test_staged_bracket_activation_links_ouo_siblings_once() {
        let parent_id = ClientOrderId::from("O-PARENT");
        let first_id = ClientOrderId::from("O-CHILD-1");
        let second_id = ClientOrderId::from("O-CHILD-2");
        let mut state = StagedBracketState::default();
        state.stage(
            parent_id,
            vec![
                staged_child(first_id.as_str(), second_id.as_str()),
                staged_child(second_id.as_str(), first_id.as_str()),
            ],
        );

        let activated = state.activate(&parent_id).expect("staged children");
        let sibling = state
            .take_active_sibling(&first_id)
            .expect("active OUO sibling");

        assert_eq!(activated.len(), 2);
        assert_eq!(sibling.order.client_order_id(), second_id);
        assert!(state.activate(&parent_id).is_none());
        assert!(state.take_active_sibling(&second_id).is_none());
    }

    #[rstest]
    fn test_restored_active_bracket_rebuilds_ouo_without_reactivation() {
        let parent_id = ClientOrderId::from("O-PARENT");
        let first_id = ClientOrderId::from("O-CHILD-1");
        let second_id = ClientOrderId::from("O-CHILD-2");
        let mut state = StagedBracketState::default();
        state.restore_active(&[
            staged_child(first_id.as_str(), second_id.as_str()),
            staged_child(second_id.as_str(), first_id.as_str()),
        ]);

        let sibling = state
            .take_active_sibling(&first_id)
            .expect("restored OUO sibling");

        assert!(state.activate(&parent_id).is_none());
        assert_eq!(sibling.order.client_order_id(), second_id);
        assert!(state.take_active_sibling(&second_id).is_none());
    }

    #[rstest]
    #[case::base(false)]
    #[case::quote(true)]
    fn test_restore_order_context_tracks_only_base_quantity(#[case] quote_quantity: bool) {
        let client = make_execution_client();
        let order = limit_order_with_flags("O-RESTORED-QTY", quote_quantity, false);
        let request = staged_child("O-RESTORED-QTY", "O-SIBLING").request;

        client.restore_order_context(&order, &request);

        let client_order_id = order.client_order_id();
        assert_eq!(
            client
                .ws_dispatch_state
                .lookup_context(&client_order_id)
                .is_none(),
            quote_quantity,
        );
        assert_eq!(
            client
                .http_client
                .cached_client_order_id_cloid(&client_order_id),
            request.cloid,
        );
    }

    #[rstest]
    fn test_restore_order_context_keeps_tracked_venue_order_id() {
        let client = make_execution_client();
        let mut order = limit_order_with_flags("O-RESTORED", false, false);
        let request = staged_child("O-RESTORED", "O-SIBLING").request;
        let client_order_id = order.client_order_id();
        let account_id = client.core.account_id;
        let submitted = OrderSubmittedSpec::builder()
            .client_order_id(client_order_id)
            .account_id(account_id)
            .build();
        let accepted = OrderAcceptedSpec::builder()
            .client_order_id(client_order_id)
            .venue_order_id(VenueOrderId::from("901"))
            .account_id(account_id)
            .build();
        order.apply(OrderEventAny::Submitted(submitted)).unwrap();
        order.apply(OrderEventAny::Accepted(accepted)).unwrap();

        client.restore_order_context(&order, &request);
        let restored = client
            .ws_dispatch_state
            .cached_venue_order_id(&client_order_id);

        // A modify gives the order a new venue order ID before the cache applies the event
        let modified = VenueOrderId::from("902");
        client
            .ws_dispatch_state
            .record_venue_order_id(client_order_id, modified);
        client.restore_order_context(&order, &request);

        assert_eq!(restored, Some(VenueOrderId::from("901")));
        assert_eq!(
            client
                .ws_dispatch_state
                .cached_venue_order_id(&client_order_id),
            Some(modified)
        );
    }

    #[rstest]
    fn test_staged_bracket_child_cancel_preserves_other_child_for_parent_fill() {
        let parent_id = ClientOrderId::from("O-PARENT");
        let first_id = ClientOrderId::from("O-CHILD-1");
        let second_id = ClientOrderId::from("O-CHILD-2");
        let mut state = StagedBracketState::default();
        state.stage(
            parent_id,
            vec![
                staged_child(first_id.as_str(), second_id.as_str()),
                staged_child(second_id.as_str(), first_id.as_str()),
            ],
        );

        let canceled = state.cancel_child(&first_id).expect("staged child");
        let remaining = state.activate(&parent_id).expect("remaining child");

        assert_eq!(canceled.client_order_id(), first_id);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].order.client_order_id(), second_id);
    }

    #[rstest]
    fn test_staged_bracket_parent_cancel_returns_all_unsubmitted_children() {
        let parent_id = ClientOrderId::from("O-PARENT");
        let first_id = ClientOrderId::from("O-CHILD-1");
        let second_id = ClientOrderId::from("O-CHILD-2");
        let mut state = StagedBracketState::default();
        state.stage(
            parent_id,
            vec![
                staged_child(first_id.as_str(), second_id.as_str()),
                staged_child(second_id.as_str(), first_id.as_str()),
            ],
        );

        let canceled = state.cancel_for_parent(&parent_id);
        let canceled_ids = canceled
            .iter()
            .map(Order::client_order_id)
            .collect::<Vec<_>>();

        assert_eq!(canceled_ids, vec![first_id, second_id]);
        assert!(state.activate(&parent_id).is_none());
    }

    #[rstest]
    fn test_build_ouo_resize_request_sends_sibling_leaves_quantity() {
        let sibling = staged_child("O-CHILD-2", "O-CHILD-1");

        let request =
            build_ouo_resize_request(&sibling, Quantity::from("0.7"), Quantity::from("0.2"))
                .expect("resized request");
        let exhausted =
            build_ouo_resize_request(&sibling, Quantity::from("0.2"), Quantity::from("0.2"));

        assert_eq!(request.size, Decimal::new(5, 1));
        assert_eq!(request.cloid, sibling.request.cloid);
        assert!(exhausted.is_none());
    }

    #[rstest]
    #[case::independent_orders(
        vec![
            limit_order("O-001", false, None, None, None),
            limit_order("O-002", false, None, None, None),
        ],
        HyperliquidExchangeGrouping::Na,
    )]
    #[case::bracket_oto(
        vec![
            limit_order("O-001", false, Some(ContingencyType::Oto), Some(vec!["O-002", "O-003"]), None),
            limit_order("O-002", true, Some(ContingencyType::Oco), Some(vec!["O-003"]), Some("O-001")),
            stop_order("O-003", true, Some(ContingencyType::Oco), Some(vec!["O-002"]), Some("O-001")),
        ],
        HyperliquidExchangeGrouping::NormalTpsl,
    )]
    #[case::bracket_oto_with_factory_ouo_children(
        vec![
            limit_order("O-001", false, Some(ContingencyType::Oto), Some(vec!["O-002", "O-003"]), None),
            limit_order("O-002", true, Some(ContingencyType::Ouo), Some(vec!["O-003"]), Some("O-001")),
            stop_order("O-003", true, Some(ContingencyType::Ouo), Some(vec!["O-002"]), Some("O-001")),
        ],
        HyperliquidExchangeGrouping::NormalTpsl,
    )]
    #[case::oto_not_bracket_shaped(
        vec![
            limit_order("O-001", false, Some(ContingencyType::Oto), Some(vec!["O-002"]), None),
            limit_order("O-002", false, Some(ContingencyType::Oto), Some(vec!["O-001"]), None),
        ],
        HyperliquidExchangeGrouping::Na,
    )]
    #[case::oco_all_reduce_only(
        vec![
            limit_order("O-001", true, Some(ContingencyType::Oco), Some(vec!["O-002"]), None),
            stop_order("O-002", true, Some(ContingencyType::Oco), Some(vec!["O-001"]), None),
        ],
        HyperliquidExchangeGrouping::PositionTpsl,
    )]
    #[case::oco_not_all_reduce_only(
        vec![
            limit_order("O-001", false, Some(ContingencyType::Oco), Some(vec!["O-002"]), None),
            stop_order("O-002", true, Some(ContingencyType::Oco), Some(vec!["O-001"]), None),
        ],
        HyperliquidExchangeGrouping::Na,
    )]
    #[case::oto_with_non_oco_children(
        vec![
            limit_order("O-001", false, Some(ContingencyType::Oto), Some(vec!["O-002", "O-003"]), None),
            limit_order("O-002", true, None, None, None),
            stop_order("O-003", true, None, None, None),
        ],
        HyperliquidExchangeGrouping::Na,
    )]
    #[case::mixed_oco_and_plain_reduce_only(
        vec![
            limit_order("O-001", true, Some(ContingencyType::Oco), Some(vec!["O-002"]), None),
            stop_order("O-002", true, None, None, None),
        ],
        HyperliquidExchangeGrouping::Na,
    )]
    #[case::unlinked_oco_reduce_only(
        vec![
            limit_order("O-001", true, Some(ContingencyType::Oco), Some(vec!["O-099"]), None),
            stop_order("O-002", true, Some(ContingencyType::Oco), Some(vec!["O-098"]), None),
        ],
        HyperliquidExchangeGrouping::Na,
    )]
    #[case::single_order(
        vec![limit_order("O-001", false, None, None, None)],
        HyperliquidExchangeGrouping::Na,
    )]
    fn test_determine_order_list_grouping(
        #[case] orders: Vec<OrderAny>,
        #[case] expected: HyperliquidExchangeGrouping,
    ) {
        let result = determine_order_list_grouping(&orders);
        assert_eq!(result, expected);
    }

    #[rstest]
    #[case::market(Some(OrderType::Market), true)]
    #[case::limit(Some(OrderType::Limit), true)]
    #[case::stop_market(Some(OrderType::StopMarket), false)]
    #[case::unknown(None, false)]
    fn test_can_fast_cancel_order_only_allows_plain_order_types(
        #[case] order_type: Option<OrderType>,
        #[case] expected: bool,
    ) {
        assert_eq!(can_fast_cancel_order(order_type), expected);
    }

    #[rstest]
    fn test_split_fast_cancel_requests_preserves_request_entry_alignment() {
        let requests = vec![
            (10_u64, cancel_entry("O-FAST-1", true)),
            (20_u64, cancel_entry("O-NORMAL-1", false)),
            (30_u64, cancel_entry("O-FAST-2", true)),
            (40_u64, cancel_entry("O-NORMAL-2", false)),
        ];

        let (fast_requests, fast_entries, normal_requests, normal_entries) =
            split_fast_cancel_requests(requests);

        assert_eq!(fast_requests, vec![10, 30]);
        assert_eq!(
            client_order_ids(&fast_entries),
            vec![
                ClientOrderId::from("O-FAST-1"),
                ClientOrderId::from("O-FAST-2"),
            ]
        );
        assert!(fast_entries.iter().all(|entry| entry.fast));
        assert_eq!(normal_requests, vec![20, 40]);
        assert_eq!(
            client_order_ids(&normal_entries),
            vec![
                ClientOrderId::from("O-NORMAL-1"),
                ClientOrderId::from("O-NORMAL-2"),
            ]
        );
        assert!(normal_entries.iter().all(|entry| !entry.fast));
    }

    fn cancel_entry(client_order_id: &str, fast: bool) -> CancelEntry {
        CancelEntry {
            command_id: UUID4::default(),
            strategy_id: StrategyId::from("S-001"),
            instrument_id: InstrumentId::from(TEST_INSTRUMENT_ID),
            client_order_id: ClientOrderId::from(client_order_id),
            venue_order_id: Some(VenueOrderId::new("123")),
            symbol: Ustr::from("BTC-USD-PERP"),
            fast,
        }
    }

    fn client_order_ids(entries: &[CancelEntry]) -> Vec<ClientOrderId> {
        entries.iter().map(|entry| entry.client_order_id).collect()
    }

    fn limit_order_with_flags(id: &str, quote_quantity: bool, post_only: bool) -> OrderAny {
        OrderAny::Limit(LimitOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            InstrumentId::from(TEST_INSTRUMENT_ID),
            ClientOrderId::from(id),
            OrderSide::Buy,
            Quantity::from("0.0001"),
            Price::from("56730.0"),
            TimeInForce::Gtc,
            None,
            post_only,
            false,
            quote_quantity,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        ))
    }

    #[rstest]
    fn test_register_order_context_registers_regular_order() {
        let state = WsDispatchState::new();
        let client_order_id = ClientOrderId::from("O-REG-001");
        let order = limit_order_with_flags("O-REG-001", false, false);

        register_order_context_into(&state, &order);

        assert_eq!(
            state.lookup_context(&client_order_id),
            Some(test_context(client_order_id)),
        );
    }

    #[rstest]
    fn test_register_order_context_skips_quote_quantity_order() {
        let state = WsDispatchState::new();
        let order = limit_order_with_flags("O-QQ-001", true, false);

        register_order_context_into(&state, &order);

        // Quote-quantity orders flow through the untracked path so the engine
        // reconciles them from status reports; registering would make the
        // cumulative-fill comparison mismatch base-unit fills against the
        // quote-unit tracked quantity and leave the order stuck "open".
        assert!(
            state
                .lookup_context(&ClientOrderId::from("O-QQ-001"))
                .is_none()
        );
    }

    #[rstest]
    #[case::canceled(OrderStatus::Canceled)]
    #[case::rejected(OrderStatus::Rejected)]
    fn test_handle_execution_report_skip_keeps_cloid_mapping(#[case] status: OrderStatus) {
        // Regression guard for GH-3827: when the dispatch returns Skip (e.g.
        // the stale cancel leg of a cancel-replace), the cloid mapping must
        // stay in place so the still-open replacement order can still be
        // resolved by subsequent events.
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-SKIP");
        state.register_context(test_context(cid));
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("new-voi"));

        ws_client.cache_cloid_mapping(cloid_for("O-HER-SKIP"), cid);

        let report = make_status_report(Some("O-HER-SKIP"), "old-voi", status);
        let (terminal_skipped, corrective) = handle_execution_report(
            ExecutionReport::Order(report),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        assert!(terminal_skipped);
        assert!(corrective.is_none());
        assert!(drain_events(&mut rx).is_empty());
        assert_eq!(
            ws_client.get_cloid_mapping(&cloid_for("O-HER-SKIP")),
            Some(cid)
        );
        assert!(state.lookup_context(&cid).is_some());
    }

    #[rstest]
    #[case::pending_rejection(OrderStatus::Rejected)]
    #[case::filled_replay(OrderStatus::Filled)]
    fn test_handle_execution_report_skipped_terminal_keeps_bracket_handling(
        #[case] status: OrderStatus,
    ) {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();
        let cid = ClientOrderId::from("O-HER-BRACKET");
        state.register_context(test_context(cid));
        match status {
            OrderStatus::Rejected => state.mark_submission_pending(cid),
            OrderStatus::Filled => {
                state.insert_filled(cid);
                state.cleanup_terminal(&cid);
            }
            _ => unreachable!(),
        }

        ws_client.cache_cloid_mapping(cloid_for("O-HER-BRACKET"), cid);
        let report = make_status_report(Some("O-HER-BRACKET"), "v-bracket", status);
        let (terminal_skipped, corrective) = handle_execution_report(
            ExecutionReport::Order(report),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        assert!(!terminal_skipped);
        assert!(corrective.is_none());
        assert!(drain_events(&mut rx).is_empty());
        assert_eq!(
            ws_client.get_cloid_mapping(&cloid_for("O-HER-BRACKET")),
            Some(cid)
        );
    }

    #[rstest]
    #[case::adapter_issued(None, 1)]
    #[case::adapter_issued_chain(None, 2)]
    #[case::strategy_modify(Some(OrderStatus::PendingUpdate), 1)]
    #[case::strategy_cancel(Some(OrderStatus::PendingCancel), 1)]
    fn test_handle_execution_report_closed_replacement(
        #[case] pending_status: Option<OrderStatus>,
        #[case] modifies: usize,
        #[values(false, true)] recovery: bool,
        #[values(false, true)] replacement_first: bool,
        #[values("0", "0.00004")] filled: &str,
    ) {
        let ws_client = make_ws_client();
        let mut http_client = make_http_client();
        http_client.set_account_id(AccountId::from("HYPERLIQUID-001"));
        let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
        let defs = parse_perp_instruments(&meta, 0).unwrap();
        http_client
            .cache_instrument(&create_instrument_from_def(&defs[0], UnixNanos::default()).unwrap());
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids = FifoCache::new();
        let cid = ClientOrderId::new("O-CLOSED-REPLACEMENT");
        let original = VenueOrderId::new("100");
        let replacement = VenueOrderId::new((100 + modifies).to_string());
        let cloid = Cloid::from_client_order_id(cid);
        let mut order = limit_order_with_flags(cid.as_str(), false, false);
        state.register_context(OrderContext::from(&order));
        ws_client.cache_cloid_mapping(Ustr::from(&cloid.to_hex()), cid);
        http_client.cache_client_order_id_cloid(cid, cloid);
        super::dispatch_order_event(
            &make_status_report(Some(cid.as_str()), "100", OrderStatus::Accepted),
            &state,
            &emitter,
            UnixNanos::default(),
        );
        let filled_qty = Quantity::from(filled);
        if filled_qty > Quantity::zero(filled_qty.precision) {
            super::dispatch_order_fill(
                &make_fill_report_with_qty(Some(cid.as_str()), "100", "T-OLD", filled_qty),
                &state,
                &emitter,
                UnixNanos::default(),
            );
        }

        for event in drain_events(&mut rx) {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event, received {event:?}");
            };

            order.apply(event).unwrap();
        }

        let pending = match pending_status {
            Some(OrderStatus::PendingUpdate) => {
                Some(OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                    order.trader_id(),
                    order.strategy_id(),
                    order.instrument_id(),
                    cid,
                    order.account_id(),
                    UUID4::new(),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    false,
                    Some(original),
                    None,
                    None,
                )))
            }
            Some(OrderStatus::PendingCancel) => {
                Some(OrderEventAny::PendingCancel(OrderPendingCancel::new(
                    order.trader_id(),
                    order.strategy_id(),
                    order.instrument_id(),
                    cid,
                    order.account_id(),
                    UUID4::new(),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    false,
                    Some(original),
                    None,
                )))
            }
            None => None,
            _ => unreachable!(),
        };

        if let Some(event) = pending {
            order.apply(event).unwrap();
        }

        let targets = [Quantity::from("0.0002"), Quantity::from("0.0003")];
        let target = targets[modifies - 1];

        for quantity in targets.into_iter().take(modifies) {
            state.mark_pending_modify(cid, original, quantity, None);
            let mut request = staged_child(cid.as_str(), "O-SIBLING").request;
            request.size = quantity.as_decimal();
            state.stash_modify_request(cid, request);
        }

        let mut old_cancel = make_status_report(Some(cid.as_str()), "100", OrderStatus::Canceled);
        old_cancel.ts_accepted = UnixNanos::from(1_000_000);
        old_cancel.ts_last = UnixNanos::from(2_000_000);
        let mut new_cancel = make_status_report(Some(cid.as_str()), "101", OrderStatus::Canceled);
        new_cancel.price = Some(Price::from("56740.0"));
        new_cancel.ts_accepted = UnixNanos::from(2_000_000);
        new_cancel.ts_last = UnixNanos::from(3_000_000);
        let mut final_cancel = new_cancel.clone();
        final_cancel.venue_order_id = replacement;
        final_cancel.ts_accepted = UnixNanos::from((1 + modifies as u64) * 1_000_000);
        final_cancel.ts_last = UnixNanos::from((2 + modifies as u64) * 1_000_000);
        let mut reports: Vec<_> = [old_cancel.clone(), new_cancel, final_cancel.clone()]
            .into_iter()
            .take(modifies + 1)
            .collect();

        if replacement_first {
            reports.rotate_left(1);
        }

        let reports = if recovery {
            let entries = reports
                .iter()
                .map(|report| {
                    let mut entry = btc_order_entry(
                        report.venue_order_id.as_str().parse().unwrap(),
                        "canceled",
                        report.ts_last.as_millis(),
                        &cloid.to_hex(),
                    );
                    entry.order.timestamp = report.ts_accepted.as_millis();
                    entry.order.limit_px = report.price.unwrap().as_decimal();
                    entry.order.sz = Decimal::new(1, 4);
                    entry.order.orig_sz = Decimal::new(1, 4);
                    entry
                })
                .collect();

            reconnect_reports_from_history(
                vec![],
                entries,
                UnixNanos::default(),
                &ws_client,
                &http_client,
                &state,
            )
            .unwrap()
        } else {
            reports.into_iter().map(ExecutionReport::Order).collect()
        };

        let mut terminal_skipped = Vec::new();

        for report in reports {
            let (skipped, corrective) = handle_execution_report(
                report,
                &state,
                &emitter,
                &ws_client,
                &http_client,
                &mut pending_cloids,
                UnixNanos::default(),
            );
            terminal_skipped.push(skipped);
            assert!(corrective.is_none());
        }

        let events = drain_events(&mut rx);
        assert_eq!(events.len(), modifies + 1);
        assert!(
            events[..modifies]
                .iter()
                .all(|event| matches!(event, ExecutionEvent::Order(OrderEventAny::Updated(_)),))
        );
        assert!(matches!(
            events[modifies],
            ExecutionEvent::Order(OrderEventAny::Canceled(_))
        ));

        for event in events {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event, received {event:?}");
            };

            order.apply(event).unwrap();
        }

        let mut expected_skipped = vec![!recovery; modifies + 1];
        expected_skipped[modifies] = false;
        if replacement_first && !recovery {
            expected_skipped.rotate_left(1);
        }

        assert_eq!(terminal_skipped, expected_skipped);
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.venue_order_id(), Some(replacement));
        assert_eq!(order.quantity(), target);
        assert_eq!(order.filled_qty(), filled_qty);
        assert_eq!(order.leaves_qty(), target - filled_qty);
        assert_eq!(order.price(), Some(Price::from("56740.0")));
        assert_eq!(order.account_id(), Some(AccountId::from("HYPERLIQUID-001")));
        assert_eq!(state.pending_modify(&cid), None);
        assert_eq!(state.lookup_context(&cid), None);
        assert_eq!(
            ws_client.get_cloid_mapping(&Ustr::from(&cloid.to_hex())),
            None
        );
        assert_eq!(http_client.cached_client_order_id_cloid(&cid), None);

        for report in [final_cancel.clone(), old_cancel, final_cancel] {
            let (skipped, corrective) = handle_execution_report(
                ExecutionReport::Order(report),
                &state,
                &emitter,
                &ws_client,
                &http_client,
                &mut pending_cloids,
                UnixNanos::default(),
            );
            assert!(skipped);
            assert!(corrective.is_none());
        }

        assert!(drain_events(&mut rx).is_empty());
    }

    #[rstest]
    fn test_recovery_canceled_replacement_preserves_fill() {
        let ws_client = make_ws_client();
        let http_client = make_http_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids = FifoCache::new();
        let cid = ClientOrderId::new("O-CLOSED-FILL");
        let mut order = limit_order_with_flags(cid.as_str(), false, false);
        state.register_context(OrderContext::from(&order));
        super::dispatch_order_event(
            &make_status_report(Some(cid.as_str()), "100", OrderStatus::Accepted),
            &state,
            &emitter,
            UnixNanos::default(),
        );
        super::dispatch_order_fill(
            &make_fill_report_with_qty(
                Some(cid.as_str()),
                "100",
                "T-ORIGINAL",
                Quantity::from("0.00002"),
            ),
            &state,
            &emitter,
            UnixNanos::default(),
        );
        let target = Quantity::from("0.0002");
        state.mark_pending_modify(cid, VenueOrderId::new("100"), target, None);
        let mut request = staged_child(cid.as_str(), "O-SIBLING").request;
        request.size = target.as_decimal();
        state.stash_modify_request(cid, request);
        let mut reports = resolve_order_legs(
            vec![
                make_status_report(Some(cid.as_str()), "100", OrderStatus::Canceled),
                make_status_report(Some(cid.as_str()), "101", OrderStatus::Canceled),
            ],
            &state,
        )
        .into_iter()
        .map(ExecutionReport::Order)
        .collect::<Vec<_>>();
        reports.insert(
            1,
            ExecutionReport::Fill(make_fill_report_with_qty(
                Some(cid.as_str()),
                "101",
                "T-REPLACEMENT",
                Quantity::from("0.00004"),
            )),
        );

        for report in reports {
            let (skipped, corrective) = handle_execution_report(
                report,
                &state,
                &emitter,
                &ws_client,
                &http_client,
                &mut pending_cloids,
                UnixNanos::default(),
            );
            assert!(!skipped);
            assert!(corrective.is_none());
        }

        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [
                ExecutionEvent::Order(OrderEventAny::Accepted(_)),
                ExecutionEvent::Order(OrderEventAny::Filled(_)),
                ExecutionEvent::Order(OrderEventAny::Updated(_)),
                ExecutionEvent::Order(OrderEventAny::Filled(_)),
                ExecutionEvent::Order(OrderEventAny::Canceled(_)),
            ]
        ));

        for event in events {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event, received {event:?}");
            };

            order.apply(event).unwrap();
        }

        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::new("101")));
        assert_eq!(order.quantity(), target);
        assert_eq!(order.filled_qty(), Quantity::from("0.00006"));
        assert_eq!(order.leaves_qty(), Quantity::from("0.00014"));
        assert_eq!(state.pending_modify(&cid), None);
    }

    #[rstest]
    #[case::unfilled(None, false)]
    #[case::partially_filled(Some("0.0021"), false)]
    #[case::late_partial_fill(Some("0.0021"), true)]
    fn test_reduce_only_resize_then_cancel(#[case] traded: Option<&str>, #[case] late: bool) {
        let ws_client = make_ws_client();
        let http_client = make_http_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids = FifoCache::new();
        let cid = ClientOrderId::new("O-RESIZED");
        let mut order = limit_order(cid.as_str(), true, None, None, None);
        let quantity = Quantity::from("0.0100");
        let oid = "301";
        order.set_quantity(quantity);
        order.set_leaves_qty(quantity);
        state.register_context(OrderContext::from(&order));

        let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
        let defs = parse_perp_instruments(&meta, 0).unwrap();
        let instrument = create_instrument_from_def(&defs[1], UnixNanos::default()).unwrap();
        let account = AccountId::from("HYPERLIQUID-001");
        let ts_init = UnixNanos::default();

        let mut reports: Vec<_> = [("open", "0.01"), ("open", "0.0015"), ("canceled", "0.0015")]
            .into_iter()
            .enumerate()
            .map(|(index, (status, size))| {
                let update = serde_json::from_value(json!({
                    "order": {
                        "coin": "ETH", "side": "B", "limitPx": "3000", "sz": size,
                    "oid": 301_u64, "timestamp": 1_700_000_000_000_u64,
                        "origSz": "0.01", "reduceOnly": true, "cloid": cid.as_str(),
                    },
                    "status": status, "statusTimestamp": 1_700_000_000_000_u64 + index as u64,
                }))
                .unwrap();
                ExecutionReport::Order(
                    crate::websocket::parse::parse_ws_order_status_report(
                        &update,
                        &instrument,
                        account,
                        ts_init,
                    )
                    .unwrap(),
                )
            })
            .collect();

        if let Some(traded) = traded {
            let mut fill = make_fill_report_with_qty(
                (!late).then_some(cid.as_str()),
                oid,
                "TRADE-RESIZED",
                Quantity::from(traded),
            );
            fill.instrument_id = instrument.id();
            if late {
                reports.push(ExecutionReport::Fill(fill));
            } else {
                reports.insert(1, ExecutionReport::Fill(fill));
            }
        }

        for report in reports {
            handle_execution_report(
                report,
                &state,
                &emitter,
                &ws_client,
                &http_client,
                &mut pending_cloids,
                ts_init,
            );
        }

        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 2 + usize::from(traded.is_some()));

        for event in events {
            let event = match event {
                ExecutionEvent::Order(event) => event,
                ExecutionEvent::Report(EngineExecutionReport::Fill(fill)) if late => {
                    assert_eq!(order.status(), OrderStatus::Canceled);
                    assert_eq!(fill.venue_order_id, VenueOrderId::new(oid));
                    assert_eq!(fill.trade_id, TradeId::new("TRADE-RESIZED"));
                    nautilus_execution::reconciliation::reconcile_fill_report(
                        &order,
                        &fill,
                        &instrument,
                        ts_init,
                        false,
                    )
                    .unwrap()
                }
                _ => panic!("unexpected report {event:?}"),
            };

            order.apply(event).unwrap();
        }

        let filled = Quantity::from(traded.unwrap_or("0.0000"));
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::new(oid)));
        assert_eq!(order.quantity(), quantity);
        assert_eq!(order.filled_qty(), filled);
        assert_eq!(order.leaves_qty(), quantity - filled);
        assert!(!state.has_pending_cancels());
    }

    #[rstest]
    #[case::empty_history(true, false, "0.0021")]
    #[case::overlapping_history(true, true, "0.0036")]
    #[case::external_history(false, true, "0.0036")]
    fn test_reduce_only_snapshot_uses_distinct_trade_evidence(
        #[case] cached: bool,
        #[case] has_history: bool,
        #[case] expected: &str,
    ) {
        let cid = ClientOrderId::new("O-REDUCE-SNAPSHOT");
        let oid = "301";
        let mut order = limit_order(cid.as_str(), true, None, None, None);
        let mut report = make_status_report(Some(cid.as_str()), oid, OrderStatus::Accepted);
        report.instrument_id = order.instrument_id();
        report.price = order.price();
        report.quantity = order.quantity();
        report.reduce_only = true;
        report.filled_qty = Quantity::zero(4);

        let mut old = make_fill_report_with_qty(
            Some(cid.as_str()),
            oid,
            "TRADE-REDUCE-CACHED",
            Quantity::from("0.0021"),
        );
        old.instrument_id = order.instrument_id();
        let mut new = old.clone();
        new.trade_id = TradeId::new("TRADE-REDUCE-NEW");
        new.last_qty = Quantity::from("0.0015");

        let mut cache = Cache::default();

        if cached {
            let state = WsDispatchState::new();
            state.register_context(OrderContext::from(&order));
            let (emitter, mut rx) = test_emitter();
            super::dispatch_order_event(&report, &state, &emitter, UnixNanos::default());
            super::dispatch_order_fill(&old, &state, &emitter, UnixNanos::default());

            for event in drain_events(&mut rx) {
                let ExecutionEvent::Order(event) = event else {
                    panic!("expected tracked order event, received {event:?}");
                };

                order.apply(event).unwrap();
            }

            cache.add_order(order, None, None, false).unwrap();
        }

        let fills = if has_history {
            let mut unrelated = new.clone();
            unrelated.account_id = AccountId::new("HYPERLIQUID-002");
            vec![old, new.clone(), new, unrelated]
        } else {
            Vec::new()
        };

        let mut canceled = report.clone();
        canceled.order_status = OrderStatus::Canceled;
        let mut reports = [report, canceled];
        super::set_reduce_only_snapshot_filled_qty(&cache, &mut reports, &fills);

        assert_eq!(reports[0].order_status, OrderStatus::Accepted);
        assert_eq!(reports[1].order_status, OrderStatus::Canceled);
        assert_eq!(reports[0].filled_qty, Quantity::from(expected));
        assert_eq!(reports[1].filled_qty, Quantity::from(expected));
    }

    #[rstest]
    #[case::no_trades(false, false, true, false)]
    #[case::missed_stream_fill(true, false, true, false)]
    #[case::receiver_closed(true, true, true, false)]
    #[case::unstarted(true, false, false, false)]
    #[case::fill_history_timeout(false, false, true, true)]
    #[tokio::test]
    async fn test_reduce_only_resize_periodic_and_single_order_reports(
        #[case] traded: bool,
        #[case] receiver_closed: bool,
        #[case] started: bool,
        #[case] stall_fills: bool,
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let mut client = make_execution_client();
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        replace_exec_event_sender(tx);
        let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
        let defs = parse_perp_instruments(&meta, 0).unwrap();
        let instrument = create_instrument_from_def(&defs[0], UnixNanos::default()).unwrap();
        client.http_client.cache_instrument(&instrument);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        client
            .http_client
            .set_base_info_url(format!("http://{addr}/info"));

        if started {
            client.start().unwrap();
        }

        let canceled = Arc::new(AtomicBool::new(false));
        let fill_reads = Arc::new(AtomicUsize::new(0));
        let fill_requested = Arc::new(tokio::sync::Notify::new());
        let order = json!({
            "coin": "BTC", "side": "B", "limitPx": "60000", "sz": "0.0015",
            "oid": 301, "timestamp": 1_700_000_000_000_u64, "origSz": "0.01", "reduceOnly": true,
        });
        let cloid = "0x00000000000000000000000000000001";
        let trade_time = 1_700_000_000_100_u64;

        let router = Router::new().route(
            "/info",
            post({
                let canceled = Arc::clone(&canceled);
                let fill_reads = Arc::clone(&fill_reads);
                let fill_requested = Arc::clone(&fill_requested);
                move |Json(request): Json<Value>| {
                    let order = order.clone();
                    let canceled = Arc::clone(&canceled);
                    let fill_reads = Arc::clone(&fill_reads);
                    let fill_requested = Arc::clone(&fill_requested);

                    async move {
                        Json(match request["type"].as_str().unwrap() {
                            "frontendOpenOrders" if canceled.load(Ordering::Acquire) => json!([]),
                            "frontendOpenOrders" => json!([order]),
                            "orderStatus" => {
                                assert_eq!(request["oid"], 301);
                                json!({"status": "order", "order": {
                                    "order": order, "status": "canceled", "statusTimestamp": 1_700_000_000_200_u64,
                                }})
                            }
                            "userFills" if stall_fills => {
                                fill_reads.fetch_add(1, Ordering::Relaxed);
                                fill_requested.notify_one();
                                std::future::pending().await
                            }
                            "userFills" => {
                                fill_reads.fetch_add(1, Ordering::Relaxed);
                                let mut fills = vec![btc_user_fill(302, "0xa2", trade_time, cloid)];
                                if traded {
                                    fills.push(btc_user_fill(301, "0xa1", trade_time, cloid));
                                }

                                json!(fills)
                            }
                            other => panic!("unexpected Info request {other}"),
                        })
                    }
                }
            }),
        );

        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let ts_init = UnixNanos::default();

        let periodic = GenerateOrderStatusReports::new(
            UUID4::new(),
            ts_init,
            true,
            Some(instrument.id()),
            None,
            None,
            None,
            None,
            None,
        );

        let open = client
            .generate_order_status_reports(&periodic)
            .await
            .unwrap();

        canceled.store(true, Ordering::Release);

        let probe = GenerateOrderStatusReport::new(
            UUID4::new(),
            ts_init,
            Some(instrument.id()),
            None,
            Some(VenueOrderId::new("301")),
            None,
            None,
            None,
        );

        if receiver_closed {
            events.close();
        }

        let status = client.generate_order_status_report(&probe);

        let closed = if stall_fills {
            let advance = async {
                fill_requested.notified().await;
                tokio::time::pause();
                tokio::time::advance(super::CANCEL_FILL_LOOKUP_TIMEOUT).await;
            };

            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(status, advance).0
            })
            .await
            .unwrap()
        } else {
            status.await
        }
        .unwrap()
        .unwrap();

        assert_eq!(fill_reads.load(Ordering::Relaxed), 1);
        assert!(drain_events(&mut events).is_empty());

        if traded {
            let fills = client
                .generate_fill_reports(GenerateFillReports::new(
                    UUID4::new(),
                    ts_init,
                    Some(instrument.id()),
                    Some(VenueOrderId::new("301")),
                    None,
                    None,
                    None,
                    Some(probe.command_id),
                    None,
                ))
                .await
                .unwrap();

            let [fill] = fills.as_slice() else {
                panic!("expected the original recovery fill, received {fills:?}");
            };

            assert_eq!(fill.venue_order_id, VenueOrderId::new("301"));
            assert_eq!(fill.instrument_id, instrument.id());
            assert_eq!(fill.trade_id, btc_fill_trade_id(301, "0xa1", trade_time));
            assert_eq!(fill.last_qty, Quantity::from("0.00100"));
            assert_eq!(fill.last_px, Price::from("100000.0"));
            assert_eq!(fill.commission, Money::from("0.04 USDC"));
            assert_eq!(fill_reads.load(Ordering::Relaxed), 2);
        }

        server.abort();

        let [open] = open.as_slice() else {
            panic!("expected one periodic order report, received {open:?}");
        };

        assert_eq!(open.order_status, OrderStatus::Accepted);
        assert_eq!(closed.order_status, OrderStatus::Canceled);

        for report in [open, &closed] {
            assert_eq!(report.venue_order_id, VenueOrderId::new("301"));
            assert_eq!(report.quantity, Quantity::from("0.01000"));
            assert!(report.reduce_only);
        }

        assert_eq!(open.filled_qty, Quantity::from("0.00000"));

        assert_eq!(
            closed.filled_qty,
            Quantity::from(if traded { "0.00100" } else { "0.00000" })
        );
        assert!(drain_events(&mut events).is_empty());
    }

    #[rstest]
    fn test_canceled_replacement_preserves_late_fill() {
        let ws_client = make_ws_client();
        let http_client = make_http_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids = FifoCache::new();
        let cid = ClientOrderId::new("O-CLOSED-LATE-FILL");
        let mut order = limit_order_with_flags(cid.as_str(), false, false);
        state.register_context(OrderContext::from(&order));
        super::dispatch_order_event(
            &make_status_report(Some(cid.as_str()), "100", OrderStatus::Accepted),
            &state,
            &emitter,
            UnixNanos::default(),
        );
        let old_fill = make_fill_report_with_qty(
            Some(cid.as_str()),
            "100",
            "T-OLD-LATE",
            Quantity::from("0.00002"),
        );
        super::dispatch_order_fill(&old_fill, &state, &emitter, UnixNanos::default());
        let target = Quantity::from("0.0002");
        state.mark_pending_modify(cid, VenueOrderId::new("100"), target, None);

        for oid in ["100", "101"] {
            let (_, corrective) = handle_execution_report(
                ExecutionReport::Order(make_status_report(
                    Some(cid.as_str()),
                    oid,
                    OrderStatus::Canceled,
                )),
                &state,
                &emitter,
                &ws_client,
                &http_client,
                &mut pending_cloids,
                UnixNanos::default(),
            );
            assert!(corrective.is_none());
        }

        for event in drain_events(&mut rx) {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event");
            };

            order.apply(event).unwrap();
        }

        let late_fill = make_fill_report_with_qty(
            Some(cid.as_str()),
            "101",
            "T-NEW-LATE",
            Quantity::from("0.00004"),
        );

        for fill in [old_fill, late_fill.clone(), late_fill.clone()] {
            handle_execution_report(
                ExecutionReport::Fill(fill),
                &state,
                &emitter,
                &ws_client,
                &http_client,
                &mut pending_cloids,
                UnixNanos::default(),
            );
        }

        let events = drain_events(&mut rx);

        let [ExecutionEvent::Report(EngineExecutionReport::Fill(report))] = events.as_slice()
        else {
            panic!("expected one late fill report, received {events:?}");
        };

        assert_eq!(report.as_ref(), &late_fill);
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::new("101")));
        assert_eq!(order.quantity(), target);
        assert_eq!(order.filled_qty(), Quantity::from("0.00002"));
    }

    #[rstest]
    fn test_canceled_stop_replacement_applies_to_order(
        #[values(false, true)] recovery: bool,
        #[values(false, true)] strategy_modify: bool,
    ) {
        let ws_client = make_ws_client();
        let http_client = make_http_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids = FifoCache::new();
        let cid = ClientOrderId::new("O-CLOSED-STOP");
        let mut order = stop_order(
            cid.as_str(),
            true,
            Some(ContingencyType::Ouo),
            Some(vec!["O-TAKE-PROFIT"]),
            Some("O-PARENT"),
        );
        state.register_context(OrderContext::from(&order));
        super::dispatch_order_event(
            &make_status_report(Some(cid.as_str()), "100", OrderStatus::Accepted),
            &state,
            &emitter,
            UnixNanos::default(),
        );

        for event in drain_events(&mut rx) {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event");
            };

            order.apply(event).unwrap();
        }

        if strategy_modify {
            order
                .apply(OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                    order.trader_id(),
                    order.strategy_id(),
                    order.instrument_id(),
                    cid,
                    order.account_id(),
                    UUID4::new(),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    false,
                    Some(VenueOrderId::new("100")),
                    None,
                    None,
                )))
                .unwrap();
        }

        let target = Quantity::from("0.8");
        state.mark_pending_modify(cid, VenueOrderId::new("100"), target, None);

        let mut reports: Vec<_> = ["100", "101"]
            .into_iter()
            .map(|oid| {
                let mut report = make_status_report(Some(cid.as_str()), oid, OrderStatus::Canceled);
                report.instrument_id = order.instrument_id();
                report.order_type = OrderType::StopMarket;
                report.trigger_price = Some(Price::from("2790.00"));
                report
            })
            .collect();

        if recovery {
            reports = resolve_order_legs(reports, &state);
        }

        for report in reports {
            let (_, corrective) = handle_execution_report(
                ExecutionReport::Order(report),
                &state,
                &emitter,
                &ws_client,
                &http_client,
                &mut pending_cloids,
                UnixNanos::default(),
            );
            assert!(corrective.is_none());
        }

        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [
                ExecutionEvent::Order(OrderEventAny::Updated(_)),
                ExecutionEvent::Order(OrderEventAny::Canceled(_))
            ]
        ));

        for event in events {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event");
            };

            order.apply(event).unwrap();
        }

        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::new("101")));
        assert_eq!(order.quantity(), target);
        assert_eq!(order.price(), None);
        assert_eq!(order.trigger_price(), Some(Price::from("2790.00")));
        assert_eq!(order.filled_qty().as_decimal(), Decimal::ZERO);
        assert_eq!(order.leaves_qty(), target);
    }

    #[rstest]
    fn test_canceled_replacement_promotes_and_waits_for_fills() {
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-REPLACE-PARTIAL");
        state.register_context(test_context(cid));
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("100"));
        state.mark_pending_modify(
            cid,
            VenueOrderId::new("100"),
            Quantity::from("0.0001"),
            None,
        );

        let mut canceled = make_status_report(Some(cid.as_str()), "101", OrderStatus::Canceled);
        canceled.price = Some(Price::from("56740.0"));
        canceled.filled_qty = Quantity::from("0.00004");
        assert_eq!(
            super::dispatch_order_event(&canceled, &state, &emitter, UnixNanos::default()),
            super::DispatchOutcome::Skip,
        );

        let fill = make_fill_report_with_qty(
            Some(cid.as_str()),
            "101",
            "T-REPLACE-1",
            Quantity::from("0.00004"),
        );
        super::dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());

        for released in state
            .recv_released_cancels(|_| true)
            .now_or_never()
            .unwrap_or_default()
        {
            super::dispatch_order_event(&released, &state, &emitter, UnixNanos::default());
        }

        let events = drain_events(&mut rx);
        let [
            ExecutionEvent::Order(OrderEventAny::Updated(updated)),
            ExecutionEvent::Order(OrderEventAny::Filled(_)),
            ExecutionEvent::Order(OrderEventAny::Canceled(_)),
        ] = events.as_slice()
        else {
            panic!("expected Updated, Filled, Canceled: {events:?}");
        };
        assert_eq!(updated.venue_order_id, Some(VenueOrderId::new("101")));
        assert_eq!(updated.price, canceled.price);
    }

    #[rstest]
    fn test_promotion_clears_parked_cancel_for_old_leg() {
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-EXT-MOD-PARKED");
        state.register_context(test_context(cid));
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("100"));

        let mut old_cancel = make_status_report(Some(cid.as_str()), "100", OrderStatus::Canceled);
        old_cancel.filled_qty = Quantity::from("0.00004");
        assert_eq!(
            super::dispatch_order_event(&old_cancel, &state, &emitter, UnixNanos::default()),
            super::DispatchOutcome::Skip,
        );

        let mut new_accept = make_status_report(Some(cid.as_str()), "101", OrderStatus::Accepted);
        new_accept.price = Some(Price::from("56740.0"));
        assert_eq!(
            super::dispatch_order_event(&new_accept, &state, &emitter, UnixNanos::default()),
            super::DispatchOutcome::Tracked,
        );

        let new_cancel = make_status_report(Some(cid.as_str()), "101", OrderStatus::Canceled);
        assert_eq!(
            super::dispatch_order_event(&new_cancel, &state, &emitter, UnixNanos::default()),
            super::DispatchOutcome::Tracked,
        );

        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [
                ExecutionEvent::Order(OrderEventAny::Updated(_)),
                ExecutionEvent::Order(OrderEventAny::Canceled(_)),
            ]
        ));
    }

    #[rstest]
    #[case::fill_before_status(OrderStatus::Rejected, 2, None, "0.00005")]
    #[case::status_before_fill(OrderStatus::Rejected, 0, None, "0.00005")]
    #[case::status_between_fills(OrderStatus::Rejected, 1, None, "0.00005")]
    #[case::dispatch_fill_evidence(OrderStatus::Rejected, 2, None, "0")]
    #[case::post_before_fill(OrderStatus::Rejected, 0, Some(true), "0.00005")]
    #[case::post_after_fill(OrderStatus::Rejected, 2, Some(true), "0")]
    #[case::post_success_before_fill(OrderStatus::Rejected, 0, Some(false), "0.00005")]
    #[case::post_success_after_fill(OrderStatus::Rejected, 2, Some(false), "0.00005")]
    #[case::cancel_fill_before_status(OrderStatus::Canceled, 2, None, "0.00005")]
    #[case::cancel_status_before_fill(OrderStatus::Canceled, 0, None, "0.00005")]
    #[case::cancel_status_between_fills(OrderStatus::Canceled, 1, None, "0.00005")]
    #[case::cancel_post_success_before_fill(OrderStatus::Canceled, 0, Some(false), "0.00005")]
    #[tokio::test]
    async fn test_partial_fill_terminal_preserves_order_and_position(
        #[case] status: OrderStatus,
        #[case] fills_before_status: usize,
        #[case] post_rejection: Option<bool>,
        #[case] report_filled_qty: &str,
    ) {
        let ws_client = make_ws_client();
        let http_client = make_http_client();
        let (emitter, mut rx) = test_emitter();
        let state = Arc::new(WsDispatchState::new());
        let mut pending_cloids = FifoCache::new();
        let cid = ClientOrderId::new("O-PARTIAL-REJECTION");
        let order = limit_order_with_flags(cid.as_str(), false, false);
        let context = OrderContext::from(&order);
        state.register_context(context);
        if post_rejection.is_some() {
            state.mark_submission_pending(cid);
        }

        ws_client.cache_cloid_mapping(cloid_for(cid.as_str()), cid);

        let instrument = InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(context.identity.instrument_id)
                .raw_symbol("BTC".into())
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USD())
                .settlement_currency(Currency::USD())
                .is_inverse(false)
                .price_precision(1)
                .size_precision(5)
                .price_increment(Price::from("0.1"))
                .size_increment(Quantity::from("0.00001"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        );
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache.borrow_mut().add_instrument(instrument).unwrap();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, true)
            .unwrap();

        let account_state = AccountState::new(
            AccountId::from("HYPERLIQUID-001"),
            AccountType::Margin,
            vec![AccountBalance::new(
                Money::from("10000 USD"),
                Money::from("0 USD"),
                Money::from("10000 USD"),
            )],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            Some(Currency::USD()),
        );
        let account = AccountAny::Margin(MarginAccount::new(account_state, true));
        cache.borrow_mut().add_account(account).unwrap();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
        let mut fills = Vec::new();

        for (trade_id, quantity, price, commission) in [
            ("T-PARTIAL-1", "0.00002", "56730.0", "0.17 USD"),
            ("T-PARTIAL-2", "0.00003", "56731.0", "0.29 USD"),
            ("T-PARTIAL-LATE", "0.00001", "56732.0", "0.11 USD"),
        ] {
            let mut fill = make_fill_report_with_qty(
                Some(cid.as_str()),
                "100",
                trade_id,
                Quantity::from(quantity),
            );
            fill.last_px = Price::from(price);
            fill.commission = Money::from(commission);
            fills.push(fill);
        }

        let mut status_report = make_status_report(Some(cid.as_str()), "100", status);
        status_report.filled_qty = Quantity::from(report_filled_qty);
        if status == OrderStatus::Canceled {
            status_report.cancel_reason = Some("Unfilled remainder canceled".to_string());
        }

        let mut reports: Vec<_> = fills[..fills_before_status]
            .iter()
            .cloned()
            .map(ExecutionReport::Fill)
            .collect();
        reports.push(ExecutionReport::Order(status_report.clone()));
        reports.push(ExecutionReport::Order(status_report.clone()));
        for report in reports {
            handle_execution_report(
                report,
                &state,
                &emitter,
                &ws_client,
                &http_client,
                &mut pending_cloids,
                UnixNanos::default(),
            );
        }

        if let Some(rejected) = post_rejection {
            let tasks = TaskGroup::new();

            let route = PostRejectionRoute::new(
                &emitter,
                &ws_client,
                &http_client,
                state.clone(),
                tasks.spawner().unwrap(),
                None,
            );

            if rejected {
                let closed = route.emit_once(
                    &order,
                    "Order rejected by exchange",
                    UnixNanos::default(),
                    &cloid_for(cid.as_str()),
                );
                assert_eq!(closed, fills_before_status == 2);
            } else {
                route.resolve_without_post_rejection(
                    &order,
                    UnixNanos::default(),
                    &cloid_for(cid.as_str()),
                );
            }
        }

        for fill in fills[fills_before_status..2]
            .iter()
            .flat_map(|fill| [fill, fill])
        {
            handle_execution_report(
                ExecutionReport::Fill(fill.clone()),
                &state,
                &emitter,
                &ws_client,
                &http_client,
                &mut pending_cloids,
                UnixNanos::default(),
            );
        }

        if fills_before_status < 2 {
            let released = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                state.recv_released_cancels(|_| true),
            )
            .await
            .unwrap();
            assert_eq!(released.len(), 1);

            for report in released {
                assert_eq!(report.order_status, OrderStatus::Canceled);
                assert_eq!(report.filled_qty, Quantity::from("0.00005"));
                handle_execution_report(
                    ExecutionReport::Order(report),
                    &state,
                    &emitter,
                    &ws_client,
                    &http_client,
                    &mut pending_cloids,
                    UnixNanos::default(),
                );
            }
        }

        let mut replay = status_report;
        replay.client_order_id = Some(ClientOrderId::new(cloid_for(cid.as_str()).as_str()));
        let (skipped, _) = handle_execution_report(
            ExecutionReport::Order(replay),
            &state,
            &emitter,
            &ws_client,
            &http_client,
            &mut pending_cloids,
            UnixNanos::default(),
        );
        assert!(skipped);
        let mut late = fills[2].clone();
        late.client_order_id = None;

        for _ in 0..2 {
            handle_execution_report(
                ExecutionReport::Fill(late.clone()),
                &state,
                &emitter,
                &ws_client,
                &http_client,
                &mut pending_cloids,
                UnixNanos::default(),
            );
        }

        let events = drain_events(&mut rx);
        let mut terminal_count = 0;

        for event in events {
            match event {
                ExecutionEvent::Order(event) => {
                    assert!(!matches!(event, OrderEventAny::Rejected(_)));
                    if let OrderEventAny::Canceled(canceled) = &event {
                        assert_eq!(
                            canceled.reason,
                            (status == OrderStatus::Canceled)
                                .then(|| Ustr::from("Unfilled remainder canceled")),
                        );
                        terminal_count += 1;
                    }
                    engine.process(&event);
                }
                ExecutionEvent::Report(report) => engine.reconcile_execution_report(&report),
                other => panic!("unexpected event: {other:?}"),
            }
        }

        let cache = cache.borrow();
        let order = cache.order(&cid).unwrap();
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(terminal_count, 1);
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::new("100")));
        assert_eq!(order.quantity(), Quantity::from("0.0001"));
        assert_eq!(order.filled_qty(), Quantity::from("0.00006"));
        assert_eq!(order.leaves_qty(), Quantity::from("0.00004"));
        assert_eq!(
            order.trade_ids(),
            fills.iter().map(|fill| &fill.trade_id).collect::<Vec<_>>()
        );
        assert_eq!(
            order.commissions().values().copied().collect::<Vec<_>>(),
            vec![Money::from("0.57 USD")]
        );
        assert_eq!(positions.len(), 1);
        assert_fills_preserved(&order, &context, &fills, positions[0].id);
        assert_eq!(positions[0].quantity, Quantity::from("0.00006"));
        assert_eq!(positions[0].commissions(), vec![Money::from("0.57 USD")]);
        assert_eq!(
            positions[0].trade_ids(),
            fills.iter().map(|fill| fill.trade_id).collect::<Vec<_>>()
        );
        assert!(state.lookup_context(&cid).is_none());
        assert_eq!(state.previous_filled_qty(&cid), None);
        assert_eq!(ws_client.get_cloid_mapping(&cloid_for(cid.as_str())), None);
    }

    #[rstest]
    #[case::open(false)]
    #[case::closed(true)]
    fn test_restored_partially_filled_order_cancels_without_parking(#[case] closed: bool) {
        let (emitter, mut rx) = test_emitter();
        let cid = ClientOrderId::new("O-RESTORED-PARTIAL");
        let mut order = limit_order_with_flags(cid.as_str(), false, false);
        let prior = WsDispatchState::new();
        prior.register_context(OrderContext::from(&order));
        let prior_fill = make_fill_report_with_qty(
            Some(cid.as_str()),
            "100",
            "T-PRIOR",
            Quantity::from("0.00004"),
        );
        super::dispatch_order_fill(&prior_fill, &prior, &emitter, UnixNanos::default());

        let mut canceled = make_status_report(Some(cid.as_str()), "100", OrderStatus::Canceled);
        canceled.filled_qty = Quantity::from("0.00004");
        if closed {
            super::dispatch_order_event(&canceled, &prior, &emitter, UnixNanos::default());
        }

        for event in drain_events(&mut rx) {
            if let ExecutionEvent::Order(event) = event {
                order.apply(event).unwrap();
            }
        }

        let restored = WsDispatchState::new();
        restored.restore_order(&order);

        let outcome =
            super::dispatch_order_event(&canceled, &restored, &emitter, UnixNanos::default());

        if closed {
            assert_eq!(outcome, super::DispatchOutcome::Skip);
            assert!(drain_events(&mut rx).is_empty());
            assert_eq!(
                super::dispatch_order_fill(&prior_fill, &restored, &emitter, UnixNanos::default()),
                super::DispatchOutcome::Skip,
            );
            let late = make_fill_report_with_qty(
                Some(cid.as_str()),
                "100",
                "T-LATE",
                Quantity::from("0.00001"),
            );
            assert_eq!(
                super::dispatch_order_fill(&late, &restored, &emitter, UnixNanos::default()),
                super::DispatchOutcome::External,
            );
        } else {
            assert_eq!(outcome, super::DispatchOutcome::Tracked);
            assert!(matches!(
                drain_events(&mut rx).as_slice(),
                [ExecutionEvent::Order(OrderEventAny::Canceled(_))]
            ));
        }

        assert!(
            futures_util::FutureExt::now_or_never(restored.recv_released_cancels(|_| true))
                .is_none()
        );
        assert!(restored.lookup_context(&cid).is_none());
    }

    #[rstest]
    fn test_restored_corrected_fill_waits_for_new_trade() {
        let (emitter, mut rx) = test_emitter();
        let cid = ClientOrderId::new("O-RESTORED-CORRECTED");
        let mut order = limit_order_with_flags(cid.as_str(), false, false);
        let prior = WsDispatchState::new();
        prior.register_context(OrderContext::from(&order));
        let initial = make_fill_report_with_qty(
            Some(cid.as_str()),
            "100",
            "T-CORRECTED",
            Quantity::from("0.00004"),
        );
        super::dispatch_order_fill(&initial, &prior, &emitter, UnixNanos::default());
        let events = drain_events(&mut rx);
        let [
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)),
            ExecutionEvent::Order(OrderEventAny::Filled(fill)),
        ] = events.as_slice()
        else {
            panic!("expected accepted and filled events: {events:?}");
        };
        order
            .apply(OrderEventAny::Accepted(accepted.clone()))
            .unwrap();
        order.apply(OrderEventAny::Filled(fill.clone())).unwrap();

        let mut repriced = fill.clone();
        repriced.event_id = UUID4::new();
        repriced.last_px = Price::from("56731.0");
        repriced.reconciliation = true;
        order.apply(OrderEventAny::Filled(repriced)).unwrap();
        let voided = OrderFillVoidedSpec::builder()
            .trader_id(fill.trader_id)
            .strategy_id(fill.strategy_id)
            .instrument_id(fill.instrument_id)
            .client_order_id(fill.client_order_id)
            .venue_order_id(fill.venue_order_id)
            .account_id(fill.account_id)
            .trade_id(fill.trade_id)
            .voided_qty(Quantity::from("0.00002"))
            .order_side(fill.order_side)
            .order_type(fill.order_type)
            .last_px(fill.last_px)
            .currency(fill.currency)
            .liquidity_side(fill.liquidity_side)
            .is_reopened(true)
            .build();
        order.apply(OrderEventAny::FillVoided(voided)).unwrap();

        let restored = WsDispatchState::new();
        restored.restore_order(&order);
        let mut canceled = make_status_report(Some(cid.as_str()), "100", OrderStatus::Canceled);
        canceled.filled_qty = Quantity::from("0.00003");
        let outcome =
            super::dispatch_order_event(&canceled, &restored, &emitter, UnixNanos::default());
        let new_fill = make_fill_report_with_qty(
            Some(cid.as_str()),
            "100",
            "T-AFTER-RESTORE",
            Quantity::from("0.00001"),
        );
        super::dispatch_order_fill(&new_fill, &restored, &emitter, UnixNanos::default());

        assert_eq!(order.filled_qty(), Quantity::from("0.00002"));
        assert_eq!(outcome, super::DispatchOutcome::Skip);
        assert_eq!(
            restored.recv_released_cancels(|_| true).now_or_never(),
            Some(vec![canceled])
        );
    }

    #[rstest]
    #[case(OrderStatus::Canceled, "0.00004", None, true)]
    #[case(OrderStatus::Canceled, "0", Some("0.00004"), true)]
    #[case(OrderStatus::Rejected, "0.00004", None, true)]
    #[case(OrderStatus::Rejected, "0", None, false)]
    fn test_staged_parent_terminal_fill_evidence(
        #[case] status: OrderStatus,
        #[case] filled_qty: &str,
        #[case] previous_qty: Option<&str>,
        #[case] has_fill: bool,
    ) {
        let cid = ClientOrderId::new("O-STAGED-TERMINAL");
        let state = WsDispatchState::new();
        if let Some(previous_qty) = previous_qty {
            state.record_filled_qty(cid, Quantity::from(previous_qty));
        }
        let mut report = make_status_report(Some(cid.as_str()), "100", status);
        report.filled_qty = Quantity::from(filled_qty);
        let ts_last = report.ts_last;
        let report = ExecutionReport::Order(report);
        assert_eq!(
            super::staged_parent_terminal(&report, &state),
            Some((cid, ts_last, has_fill))
        );
    }

    fn assert_fills_preserved(
        order: &OrderAny,
        context: &OrderContext,
        reports: &[FillReport],
        position_id: PositionId,
    ) {
        let applied_fills: Vec<_> = order
            .events()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .collect();

        assert_eq!(applied_fills.len(), reports.len());

        for (applied, reported) in applied_fills.iter().zip(reports) {
            assert_eq!(applied.client_order_id, context.identity.client_order_id);
            assert_eq!(applied.strategy_id, context.identity.strategy_id);
            assert_eq!(applied.instrument_id, reported.instrument_id);
            assert_eq!(applied.venue_order_id, reported.venue_order_id);
            assert_eq!(applied.account_id, reported.account_id);
            assert_eq!(applied.trade_id, reported.trade_id);
            assert_eq!(applied.order_side, reported.order_side);
            assert_eq!(applied.order_type, context.identity.order_type);
            assert_eq!(applied.last_qty, reported.last_qty);
            assert_eq!(applied.last_px, reported.last_px);
            assert_eq!(applied.commission, Some(reported.commission));
            assert_eq!(applied.liquidity_side, reported.liquidity_side);
            assert_eq!(applied.position_id, Some(position_id));
            assert_eq!(applied.ts_event, reported.ts_event);
        }
    }

    #[rstest]
    #[case::weaker_duplicate("0.00005", "0", true)]
    #[case::stronger_duplicate("0", "0.00005", false)]
    fn test_submission_rejection_retains_reported_fills(
        #[case] first_qty: &str,
        #[case] second_qty: &str,
        #[case] retain_first: bool,
    ) {
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-PENDING-REJECTION");
        state.register_context(test_context(cid));
        state.mark_submission_pending(cid);
        let mut first = make_status_report(Some(cid.as_str()), "100", OrderStatus::Rejected);
        first.filled_qty = Quantity::from(first_qty);
        let mut second = first.clone();
        second.filled_qty = Quantity::from(second_qty);
        for report in [&first, &second] {
            assert_eq!(
                super::dispatch_order_event(report, &state, &emitter, UnixNanos::default()),
                super::DispatchOutcome::Skip
            );
        }

        let resolved = state.resolve_submission(&cid);

        let expected = if retain_first { first } else { second };
        let events = drain_events(&mut rx);
        let [ExecutionEvent::Order(OrderEventAny::Accepted(accepted))] = events.as_slice() else {
            panic!("expected acceptance while the partial rejection was buffered: {events:?}");
        };
        assert_eq!(accepted.client_order_id, cid);
        assert_eq!(accepted.venue_order_id, expected.venue_order_id);
        assert_eq!(
            state.cached_venue_order_id(&cid),
            Some(expected.venue_order_id)
        );
        assert_eq!(resolved, Some(expected));
    }

    #[rstest]
    fn test_partial_rejection_keeps_stronger_fill_evidence() {
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-PARTIAL-REPLAY");
        state.register_context(test_context(cid));
        let mut rejection = make_status_report(Some(cid.as_str()), "100", OrderStatus::Rejected);
        rejection.filled_qty = Quantity::from("0.00005");
        super::dispatch_order_event(&rejection, &state, &emitter, UnixNanos::default());
        super::dispatch_order_fill(
            &make_fill_report_with_qty(
                Some(cid.as_str()),
                "100",
                "T-FIRST",
                Quantity::from("0.00002"),
            ),
            &state,
            &emitter,
            UnixNanos::default(),
        );
        rejection.filled_qty = Quantity::from("0.00001");
        let outcome =
            super::dispatch_order_event(&rejection, &state, &emitter, UnixNanos::default());
        let events = drain_events(&mut rx);
        assert_eq!(outcome, super::DispatchOutcome::Skip);
        assert_eq!(state.lookup_context(&cid), Some(test_context(cid)));
        assert!(matches!(
            events.as_slice(),
            [
                ExecutionEvent::Order(OrderEventAny::Accepted(_)),
                ExecutionEvent::Order(OrderEventAny::Filled(_))
            ]
        ));
        assert!(
            futures_util::FutureExt::now_or_never(state.recv_released_cancels(|_| true)).is_none()
        );
    }

    #[rstest]
    fn test_full_fill_after_rejection_finishes_filled() {
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-FULL-REJECTION");
        state.register_context(test_context(cid));
        let mut rejection = make_status_report(Some(cid.as_str()), "100", OrderStatus::Rejected);
        rejection.filled_qty = Quantity::from("0.0001");
        super::dispatch_order_event(&rejection, &state, &emitter, UnixNanos::default());
        super::dispatch_order_fill(
            &make_fill_report(Some(cid.as_str()), "100", "T-FULL"),
            &state,
            &emitter,
            UnixNanos::default(),
        );
        let replay =
            super::dispatch_order_event(&rejection, &state, &emitter, UnixNanos::default());
        let events = drain_events(&mut rx);

        let [
            ExecutionEvent::Order(OrderEventAny::Accepted(_)),
            ExecutionEvent::Order(OrderEventAny::Filled(fill)),
        ] = events.as_slice()
        else {
            panic!("expected acceptance and full fill: {events:?}")
        };

        assert_eq!(fill.last_qty, Quantity::from("0.0001"));
        assert_eq!(fill.trade_id, TradeId::new("T-FULL"));
        assert_eq!(replay, super::DispatchOutcome::Skip);
        assert_eq!(state.lookup_context(&cid), None);
        assert!(
            futures_util::FutureExt::now_or_never(state.recv_released_cancels(|_| true)).is_none()
        );
    }

    #[rstest]
    fn test_partial_rejection_waits_for_its_venue_leg_fills() {
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-PARTIAL-LEG");
        state.register_context(test_context(cid));
        super::dispatch_order_fill(
            &make_fill_report_with_qty(
                Some(cid.as_str()),
                "100",
                "T-OLD",
                Quantity::from("0.00004"),
            ),
            &state,
            &emitter,
            UnixNanos::default(),
        );
        state.record_venue_order_id(cid, VenueOrderId::new("101"));
        let mut rejection = make_status_report(Some(cid.as_str()), "101", OrderStatus::Rejected);
        rejection.filled_qty = Quantity::from("0.00002");
        let outcome =
            super::dispatch_order_event(&rejection, &state, &emitter, UnixNanos::default());
        super::dispatch_order_fill(
            &make_fill_report_with_qty(
                Some(cid.as_str()),
                "100",
                "T-OLD-LATE",
                Quantity::from("0.00001"),
            ),
            &state,
            &emitter,
            UnixNanos::default(),
        );
        let events = drain_events(&mut rx);
        assert_eq!(outcome, super::DispatchOutcome::Skip);
        assert_eq!(state.lookup_context(&cid), Some(test_context(cid)));
        assert!(events.iter().all(|event| !matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Canceled(_) | OrderEventAny::Rejected(_))
        )));
        assert_eq!(
            state.previous_filled_qty(&cid),
            Some(Quantity::from("0.00005"))
        );
        let pending = state.recv_released_cancels(|_| true);
        assert!(futures_util::FutureExt::now_or_never(pending).is_none());
    }

    #[rstest]
    #[case::status_before_fill(false, true)]
    #[case::fill_before_status(true, true)]
    #[case::dispatch_fill_evidence(true, false)]
    #[tokio::test]
    async fn test_partial_rejection_preserves_staged_children_until_fill(
        #[case] fill_before_post: bool,
        #[case] report_has_fills: bool,
    ) {
        let ws_client = make_ws_client();
        let http_client = make_http_client();
        let (emitter, mut rx) = test_emitter();
        let state = Arc::new(WsDispatchState::new());
        let cid = ClientOrderId::new("O-PARTIAL-PARENT");
        let order = limit_order_with_flags(cid.as_str(), false, false);
        state.register_context(OrderContext::from(&order));
        state.mark_submission_pending(cid);
        let mut rejection = make_status_report(Some(cid.as_str()), "100", OrderStatus::Rejected);
        if report_has_fills {
            rejection.filled_qty = Quantity::from("0.00002");
        }

        let mut pending_cloids = FifoCache::new();

        let (skipped, _) = if report_has_fills {
            handle_execution_report(
                ExecutionReport::Order(rejection),
                &state,
                &emitter,
                &ws_client,
                &http_client,
                &mut pending_cloids,
                UnixNanos::default(),
            )
        } else {
            (false, None)
        };

        let brackets = Arc::new(parking_lot::Mutex::new(StagedBracketState::default()));
        brackets.lock().stage(
            cid,
            vec![
                staged_child("O-TP-PARTIAL", "O-SL-PARTIAL"),
                staged_child("O-SL-PARTIAL", "O-TP-PARTIAL"),
            ],
        );
        let tasks = TaskGroup::new();
        let route = PostRejectionRoute::with_staged_brackets(
            &emitter,
            &ws_client,
            &http_client,
            state.clone(),
            brackets.clone(),
            tasks.spawner().unwrap(),
            None,
        );
        let fill = make_fill_report_with_qty(
            Some(cid.as_str()),
            "100",
            "T-PARENT",
            Quantity::from("0.00002"),
        );

        if fill_before_post {
            super::dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());
        }

        let closed = route.emit_once(
            &order,
            "Order rejected by exchange",
            UnixNanos::default(),
            &cloid_for(cid.as_str()),
        );
        assert_eq!(skipped, report_has_fills);
        assert_eq!(closed, fill_before_post);

        if !fill_before_post {
            let events = drain_events(&mut rx);
            let [ExecutionEvent::Order(OrderEventAny::Accepted(accepted))] = events.as_slice()
            else {
                panic!("expected acceptance before the missing fill: {events:?}");
            };
            assert_eq!(accepted.client_order_id, cid);
            assert_eq!(accepted.venue_order_id, fill.venue_order_id);
            super::dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());
        }

        let children = brackets.lock().activate(&cid).unwrap();

        let released = if fill_before_post {
            Vec::new()
        } else {
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                state.recv_released_cancels(|_| true),
            )
            .await
            .unwrap()
        };

        assert_eq!(
            children
                .iter()
                .map(|child| child.order.client_order_id())
                .collect::<Vec<_>>(),
            vec![
                ClientOrderId::new("O-TP-PARTIAL"),
                ClientOrderId::new("O-SL-PARTIAL")
            ]
        );
        assert_eq!(released.len(), usize::from(!fill_before_post));

        for report in released {
            assert_eq!(report.order_status, OrderStatus::Canceled);
            assert_eq!(report.venue_order_id, VenueOrderId::new("100"));
        }
    }

    #[rstest]
    #[case::canceled(OrderStatus::Canceled)]
    #[case::rejected(OrderStatus::Rejected)]
    fn test_handle_execution_report_tracked_terminal_evicts_cloid(#[case] status: OrderStatus) {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-CANCEL");
        state.register_context(test_context(cid));
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("v-cancel"));

        ws_client.cache_cloid_mapping(cloid_for("O-HER-CANCEL"), cid);

        let report = make_status_report(Some("O-HER-CANCEL"), "v-cancel", status);
        let (terminal_skipped, corrective) = handle_execution_report(
            ExecutionReport::Order(report),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let events = drain_events(&mut rx);
        assert!(!terminal_skipped);
        assert!(corrective.is_none());
        assert_eq!(events.len(), 1);

        match status {
            OrderStatus::Canceled => assert!(matches!(
                events[0],
                ExecutionEvent::Order(OrderEventAny::Canceled(_))
            )),
            OrderStatus::Rejected => assert!(matches!(
                events[0],
                ExecutionEvent::Order(OrderEventAny::Rejected(_))
            )),
            _ => unreachable!(),
        }
        assert_eq!(
            ws_client.get_cloid_mapping(&cloid_for("O-HER-CANCEL")),
            None
        );
        assert!(state.filled_orders.contains(&cid));
        assert!(state.lookup_context(&cid).is_none());
        assert_eq!(state.cached_venue_order_id(&cid), None);
    }

    #[rstest]
    fn test_post_rejection_preserves_exact_reason_when_ws_rejection_arrives_first() {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = Arc::new(WsDispatchState::new());
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-WS-REJ");
        state.register_context(test_context(cid));
        state.mark_submission_pending(cid);
        ws_client.cache_cloid_mapping(cloid_for("O-HER-WS-REJ"), cid);

        let report = make_status_report(Some("O-HER-WS-REJ"), "v-rej", OrderStatus::Rejected);
        handle_execution_report(
            ExecutionReport::Order(report),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        assert!(drain_events(&mut rx).is_empty());
        assert_eq!(
            ws_client.get_cloid_mapping(&cloid_for("O-HER-WS-REJ")),
            Some(cid),
        );

        let order = limit_order_with_flags("O-HER-WS-REJ", false, true);
        let http_client = make_http_client();
        let tasks = TaskGroup::new();
        let rejection_route = PostRejectionRoute::new(
            &emitter,
            &ws_client,
            &http_client,
            state.clone(),
            tasks.spawner().unwrap(),
            None,
        );
        let emitted = rejection_route.emit_once(
            &order,
            "Post only order would have immediately matched, bbo was 56729.0.",
            UnixNanos::default(),
            &cloid_for("O-HER-WS-REJ"),
        );

        let events = drain_events(&mut rx);
        let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = &events[0] else {
            panic!("expected OrderRejected, received {:?}", events[0]);
        };
        assert!(emitted);
        assert_eq!(events.len(), 1);
        assert_eq!(
            rejected.reason,
            "Post only order would have immediately matched, bbo was 56729.0.",
        );
        assert!(rejected.due_post_only);
    }

    #[rstest]
    fn test_post_rejection_suppresses_late_raw_cloid_reject() {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = Arc::new(WsDispatchState::new());
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-POST-REJ");
        let cloid = cloid_for("O-HER-POST-REJ");
        let order = limit_order_with_flags("O-HER-POST-REJ", false, true);
        state.register_context(test_context(cid));
        ws_client.cache_cloid_mapping(cloid, cid);

        let http_client = make_http_client();
        let tasks = TaskGroup::new();
        let rejection_route = PostRejectionRoute::new(
            &emitter,
            &ws_client,
            &http_client,
            state.clone(),
            tasks.spawner().unwrap(),
            None,
        );
        let emitted = rejection_route.emit_once(
            &order,
            "Post only order would have immediately matched",
            UnixNanos::default(),
            &cloid,
        );

        let events = drain_events(&mut rx);
        assert!(emitted);
        assert_eq!(events.len(), 1);
        let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = &events[0] else {
            panic!("expected OrderRejected, received {:?}", events[0]);
        };
        assert_eq!(
            rejected.reason,
            "Post only order would have immediately matched",
        );
        assert!(rejected.due_post_only);
        assert_eq!(ws_client.get_cloid_mapping(&cloid), None);
        assert!(state.filled_orders.contains(&cid));
        assert!(state.terminal_cloid_seen(&cloid));

        let late_reject = make_status_report(Some(cloid.as_str()), "v-rej", OrderStatus::Rejected);
        handle_execution_report(
            ExecutionReport::Order(late_reject),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        assert!(drain_events(&mut rx).is_empty());
    }

    #[rstest]
    fn test_handle_execution_report_filled_marker_then_fill_evicts_on_fill() {
        // The status-only FILLED marker defers the cloid eviction to the
        // pending cache; the matching FillReport emits OrderFilled and then
        // evicts the cloid mapping as part of the deferred-cleanup path.
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-FILL");
        state.register_context(test_context(cid));
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("v-fill"));

        ws_client.cache_cloid_mapping(cloid_for("O-HER-FILL"), cid);

        let status_marker = make_status_report(Some("O-HER-FILL"), "v-fill", OrderStatus::Filled);
        handle_execution_report(
            ExecutionReport::Order(status_marker),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        assert!(drain_events(&mut rx).is_empty());
        assert_eq!(
            ws_client.get_cloid_mapping(&cloid_for("O-HER-FILL")),
            Some(cid)
        );

        let fill = make_fill_report(Some("O-HER-FILL"), "v-fill", "trade-fill");
        handle_execution_report(
            ExecutionReport::Fill(fill),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            ExecutionEvent::Order(OrderEventAny::Filled(_))
        ));
        assert_eq!(ws_client.get_cloid_mapping(&cloid_for("O-HER-FILL")), None);
    }

    #[rstest]
    #[case::marker_before_split_fills(true)]
    #[case::marker_after_split_fills(false)]
    fn test_handle_execution_report_split_fill_identity(#[case] marker_first: bool) {
        let ws_client = make_ws_client();
        let http = make_http_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids = FifoCache::new();
        let cid = ClientOrderId::from("O-PROBE-1");
        let cloid = cloid_for(cid.as_str());
        state.register_context(test_context(cid));
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::from("111"));
        ws_client.cache_cloid_mapping(cloid, cid);
        assert_eq!(
            http.get_or_generate_client_order_id_cloid(cid).to_hex(),
            cloid.as_str()
        );
        let marker = make_status_report(Some(cid.as_str()), "111", OrderStatus::Filled);

        let mut deliver = |report| {
            handle_execution_report(
                report,
                &state,
                &emitter,
                &ws_client,
                &http,
                &mut pending_cloids,
                UnixNanos::default(),
            );
        };

        if marker_first {
            deliver(ExecutionReport::Order(marker.clone()));
        }

        for (trade, size) in [("1", "0.00004"), ("2", "0.00006")] {
            let resolved = ws_client
                .get_cloid_mapping(&cloid)
                .unwrap_or_else(|| ClientOrderId::from(cloid.as_str()));
            let fill = make_fill_report_with_qty(
                Some(resolved.as_str()),
                "111",
                trade,
                Quantity::from(size),
            );
            deliver(ExecutionReport::Fill(fill));
        }

        if !marker_first {
            deliver(ExecutionReport::Order(marker));
        }

        let events = drain_events(&mut rx);

        let trades: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Filled(fill))
                    if fill.client_order_id == cid =>
                {
                    Some(fill.trade_id.as_str())
                }
                _ => None,
            })
            .collect();

        let ws = ws_client.get_cloid_mapping(&cloid);
        let rest = http.cached_client_order_id_cloid(&cid);
        assert_eq!(
            (trades, ws, rest, state.filled_orders.contains(&cid)),
            (vec!["1", "2"], None, None, true)
        );
    }

    /// GH-4270: when a status-only `FILLED` marker arrives before the
    /// replacement fill and the `ACCEPTED(new_voi)` is dropped, the fill itself
    /// promotes the binding (`OrderUpdated` then `OrderFilled`) and, being terminal
    /// and no longer buffered, completes the deferred cloid eviction.
    #[rstest]
    fn test_handle_execution_report_fill_under_filled_marker_promotes_and_evicts_cloid() {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-BUF");
        state.register_context(test_context(cid));
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("old-voi"));
        state.mark_pending_modify(
            cid,
            VenueOrderId::new("old-voi"),
            test_context(cid).quantity,
            None,
        );

        ws_client.cache_cloid_mapping(cloid_for("O-HER-BUF"), cid);

        let status_marker = make_status_report(Some("O-HER-BUF"), "new-voi", OrderStatus::Filled);
        handle_execution_report(
            ExecutionReport::Order(status_marker),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );
        assert!(pending_cloids.contains(&cid));
        assert_eq!(
            ws_client.get_cloid_mapping(&cloid_for("O-HER-BUF")),
            Some(cid)
        );

        let fill = make_fill_report(Some("O-HER-BUF"), "new-voi", "trade-buf");
        handle_execution_report(
            ExecutionReport::Fill(fill),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            ExecutionEvent::Order(OrderEventAny::Updated(_))
        ));
        assert!(matches!(
            events[1],
            ExecutionEvent::Order(OrderEventAny::Filled(_))
        ));
        assert_eq!(state.buffered_fill_count(&cid), 0);
        assert!(
            !pending_cloids.contains(&cid),
            "deferred cleanup must complete once the promoting fill lands",
        );
        assert_eq!(
            ws_client.get_cloid_mapping(&cloid_for("O-HER-BUF")),
            None,
            "cloid mapping must be evicted after the terminal fill",
        );
    }

    /// After a partial fill, the cancel-replace `OrderUpdated` must carry
    /// the user's absolute total, not the venue's remaining-only view.
    #[rstest]
    fn test_cancel_replace_emits_target_total_quantity() {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-CR-QTY");
        let target_total = Quantity::from("0.00020");
        let venue_remaining = Quantity::from("0.00015");

        let mut context = test_context(cid);
        context.quantity = target_total;
        state.register_context(context);
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("old-voi"));
        state.mark_pending_modify(cid, VenueOrderId::new("old-voi"), target_total, None);

        ws_client.cache_cloid_mapping(cloid_for("O-HER-CR-QTY"), cid);

        let accepted = make_status_report_with_quantity(
            Some("O-HER-CR-QTY"),
            "new-voi",
            OrderStatus::Accepted,
            venue_remaining,
        );
        handle_execution_report(
            ExecutionReport::Order(accepted),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 1);
        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Updated(updated)) => {
                assert_eq!(
                    updated.quantity, target_total,
                    "OrderUpdated must carry the engine's absolute total quantity",
                );
                assert_eq!(updated.venue_order_id, Some(VenueOrderId::new("new-voi")));
            }
            other => panic!("expected OrderUpdated, found {other:?}"),
        }

        // Terminal-fill detection uses the context's absolute target quantity
        let context = state
            .lookup_context(&cid)
            .expect("context should still be tracked");
        assert_eq!(context.quantity, target_total);

        assert!(state.pending_modify(&cid).is_none());
        assert!(state.pending_modify_target_qty(&cid).is_none());
        assert_eq!(
            state.cached_venue_order_id(&cid),
            Some(VenueOrderId::new("new-voi")),
        );
    }

    /// Without a target-qty marker (e.g. reconcile-driven modifies), the
    /// promotion falls back to `report.quantity`.
    #[rstest]
    fn test_cancel_replace_without_marker_falls_back_to_report_quantity() {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-CR-EXT");
        state.register_context(test_context(cid));
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("old-voi"));

        ws_client.cache_cloid_mapping(cloid_for("O-HER-CR-EXT"), cid);

        let report_qty = Quantity::from("0.0005");
        let accepted = make_status_report_with_quantity(
            Some("O-HER-CR-EXT"),
            "new-voi",
            OrderStatus::Accepted,
            report_qty,
        );
        handle_execution_report(
            ExecutionReport::Order(accepted),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 1);
        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Updated(updated)) => {
                assert_eq!(updated.quantity, report_qty);
            }
            other => panic!("expected OrderUpdated, found {other:?}"),
        }
    }

    fn limit_request(size: Decimal) -> HyperliquidExchangePlaceOrderRequest {
        HyperliquidExchangePlaceOrderRequest {
            asset: 0,
            is_buy: true,
            price: "88.949".parse::<Decimal>().unwrap(),
            size,
            reduce_only: false,
            kind: HyperliquidExchangeOrderKind::Limit {
                limit: HyperliquidExchangeLimitParams {
                    tif: HyperliquidExchangeTif::Gtc,
                },
            },
            cloid: None,
        }
    }

    /// A partial fill landing mid-modify leaves the cancel-replace replacement
    /// oversized (sized at the full target). The promotion must queue a
    /// corrective reduce to `target - filled` and re-arm the marker.
    #[rstest]
    fn test_cancel_replace_queues_corrective_reduce_on_in_flight_fill() {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-4154");
        let target_total = Quantity::from("1.000");
        let old_voi = "445117664938";
        let new_voi = "445117686214";

        let mut context = test_context(cid);
        context.quantity = target_total;
        state.register_context(context);
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new(old_voi));

        state.mark_pending_modify(cid, VenueOrderId::new(old_voi), target_total, None);
        state.stash_modify_request(cid, limit_request(Decimal::from(1)));

        state.record_filled_qty(cid, Quantity::from("0.165"));

        let accepted = make_status_report_with_quantity(
            Some("O-HER-4154"),
            new_voi,
            OrderStatus::Accepted,
            Quantity::from("0.835"),
        );
        let (_, corrective) = handle_execution_report(
            ExecutionReport::Order(accepted),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 1);
        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Updated(updated)) => {
                assert_eq!(updated.quantity, target_total);
                assert_eq!(updated.venue_order_id, Some(VenueOrderId::new(new_voi)));
            }
            other => panic!("expected OrderUpdated, found {other:?}"),
        }

        let (corr_cid, queued) =
            corrective.expect("oversized replacement must queue a corrective reduce");
        assert_eq!(corr_cid, cid);
        assert_eq!(queued.oid, 445_117_686_214);
        assert_eq!(queued.request.size, "0.835".parse::<Decimal>().unwrap());
        // Marker re-armed on the new voi so the corrective's own cancel leg
        // is suppressed and a further in-flight fill chains another reduce.
        assert_eq!(state.pending_modify(&cid), Some(VenueOrderId::new(new_voi)));
        assert_eq!(state.pending_modify_target_qty(&cid), Some(target_total));

        // The queued generation is the reduce's own marker
        state.clear_modify_generation(&cid, queued.generation);
        assert!(!state.has_pending_modify(&cid));
    }

    /// GH-4270: when the replacement ACCEPTED is dropped, a fill on the new leg
    /// promotes the binding and (parity with the ACCEPTED path) queues a corrective
    /// reduce when an earlier old-leg fill left the replacement oversized.
    #[rstest]
    fn test_cancel_replace_fill_promotion_queues_corrective_reduce() {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-FILL-CORR");
        let target_total = Quantity::from("1.000");
        let old_voi = "445117664938";
        let new_voi = "445117686214";

        let mut context = test_context(cid);
        context.quantity = target_total;
        state.register_context(context);
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new(old_voi));
        state.mark_pending_modify(cid, VenueOrderId::new(old_voi), target_total, None);
        state.stash_modify_request(cid, limit_request(Decimal::from(1)));
        state.record_filled_qty(cid, Quantity::from("0.165"));

        let fill = make_fill_report_with_qty(
            Some("O-HER-FILL-CORR"),
            new_voi,
            "T-FILL-CORR",
            Quantity::from("0.100"),
        );
        let (_, corrective) = handle_execution_report(
            ExecutionReport::Fill(fill),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            ExecutionEvent::Order(OrderEventAny::Updated(_))
        ));
        assert!(matches!(
            events[1],
            ExecutionEvent::Order(OrderEventAny::Filled(_))
        ));

        let (corr_cid, queued) =
            corrective.expect("oversized replacement must queue a corrective reduce");
        assert_eq!(corr_cid, cid);
        assert_eq!(queued.oid, 445_117_686_214);
        assert_eq!(queued.request.size, "0.735".parse::<Decimal>().unwrap());
        assert_eq!(state.pending_modify(&cid), Some(VenueOrderId::new(new_voi)));
    }

    /// Without an in-flight fill the replacement is correctly sized, so the
    /// promotion must not queue a corrective reduce and must clear the marker.
    #[rstest]
    fn test_cancel_replace_no_corrective_without_in_flight_fill() {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-4154-NOFILL");
        let target_total = Quantity::from("1.000");

        let mut context = test_context(cid);
        context.quantity = target_total;
        state.register_context(context);
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("445117664938"));
        state.mark_pending_modify(cid, VenueOrderId::new("445117664938"), target_total, None);
        state.stash_modify_request(cid, limit_request(Decimal::from(1)));

        let accepted = make_status_report_with_quantity(
            Some("O-HER-4154-NOFILL"),
            "445117686214",
            OrderStatus::Accepted,
            target_total,
        );
        let (_, corrective) = handle_execution_report(
            ExecutionReport::Order(accepted),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let _ = drain_events(&mut rx);
        assert!(corrective.is_none());
        assert!(state.pending_modify(&cid).is_none());
        assert!(state.take_corrective(&cid).is_none());
        assert!(state.modify_request(&cid).is_none());
    }

    /// A fill buffered during the in-flight cancel-replace is drained before
    /// the corrective is computed, so the corrective must size from the
    /// post-drain cumulative. A pre-drain read would see 0 filled and skip it.
    #[rstest]
    fn test_cancel_replace_corrective_uses_post_drain_buffered_fill() {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-4154-BUF");
        let target_total = Quantity::from("1.000");
        let new_voi = "445117686214";

        let mut context = test_context(cid);
        context.quantity = target_total;
        state.register_context(context);
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("445117664938"));
        state.mark_pending_modify(cid, VenueOrderId::new("445117664938"), target_total, None);
        state.stash_modify_request(cid, limit_request(Decimal::from(1)));

        let buffered = make_fill_report_with_qty(
            Some("O-HER-4154-BUF"),
            new_voi,
            "trade-buf-4154",
            Quantity::from("0.165"),
        );
        state.buffer_fill(cid, buffered);

        let accepted = make_status_report_with_quantity(
            Some("O-HER-4154-BUF"),
            new_voi,
            OrderStatus::Accepted,
            Quantity::from("0.835"),
        );
        let (_, corrective) = handle_execution_report(
            ExecutionReport::Order(accepted),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let _ = drain_events(&mut rx);
        let (_, queued) =
            corrective.expect("buffered fill drained before compute must still queue a corrective");
        assert_eq!(queued.request.size, "0.835".parse::<Decimal>().unwrap());
    }

    /// When an in-flight fill brings cumulative filled to exactly the target,
    /// the remaining is zero, so no corrective (a reduce-to-zero is not valid)
    /// must be queued and the marker is cleared.
    #[rstest]
    fn test_cancel_replace_no_corrective_when_filled_equals_target() {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-4154-EXACT");
        let target_total = Quantity::from("1.000");

        let mut context = test_context(cid);
        context.quantity = target_total;
        state.register_context(context);
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("445117664938"));
        state.mark_pending_modify(cid, VenueOrderId::new("445117664938"), target_total, None);
        state.stash_modify_request(cid, limit_request(Decimal::from(1)));
        state.record_filled_qty(cid, target_total);

        let accepted = make_status_report_with_quantity(
            Some("O-HER-4154-EXACT"),
            "445117686214",
            OrderStatus::Accepted,
            target_total,
        );
        let (_, corrective) = handle_execution_report(
            ExecutionReport::Order(accepted),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let _ = drain_events(&mut rx);
        assert!(corrective.is_none());
        assert!(state.pending_modify(&cid).is_none());
    }

    /// A further in-flight fill during the corrective's own modify chains
    /// another reduce: the second promotion sizes from the new cumulative.
    #[rstest]
    fn test_cancel_replace_chains_second_corrective_reduce() {
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-4154-CHAIN");
        let target_total = Quantity::from("1.000");
        let voi3 = "445117699999";

        // State after the first corrective: marker re-armed on the prior
        // replacement, stashed request reduced to 0.835, 0.165 already filled.
        let mut context = test_context(cid);
        context.quantity = target_total;
        state.register_context(context);
        state.insert_accepted(cid);
        state.record_venue_order_id(cid, VenueOrderId::new("445117686214"));
        state.mark_pending_modify(cid, VenueOrderId::new("445117686214"), target_total, None);
        state.stash_modify_request(cid, limit_request("0.835".parse::<Decimal>().unwrap()));
        state.record_filled_qty(cid, Quantity::from("0.465"));

        let accepted = make_status_report_with_quantity(
            Some("O-HER-4154-CHAIN"),
            voi3,
            OrderStatus::Accepted,
            Quantity::from("0.535"),
        );
        let (_, corrective) = handle_execution_report(
            ExecutionReport::Order(accepted),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let _ = drain_events(&mut rx);
        let (_, queued) =
            corrective.expect("a further in-flight fill must chain another corrective");
        assert_eq!(queued.oid, 445_117_699_999);
        assert_eq!(queued.request.size, "0.535".parse::<Decimal>().unwrap());
        assert_eq!(state.pending_modify(&cid), Some(VenueOrderId::new(voi3)));
    }

    #[rstest]
    fn test_handle_execution_report_external_terminal_evicts_cloid() {
        // External (untracked) terminal reports forward to the engine via
        // send_order_status_report and immediately evict the cloid mapping
        // so the client does not leak mappings for orders it does not own.
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-EXT");
        ws_client.cache_cloid_mapping(cloid_for("O-HER-EXT"), cid);

        let report = make_status_report(Some("O-HER-EXT"), "v-ext", OrderStatus::Canceled);
        handle_execution_report(
            ExecutionReport::Order(report),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 1);
        assert!(
            matches!(events[0], ExecutionEvent::Report(_)),
            "external terminal report should forward to the engine as a report",
        );
        assert_eq!(ws_client.get_cloid_mapping(&cloid_for("O-HER-EXT")), None);
    }

    #[rstest]
    fn test_handle_execution_report_open_status_preserves_cloid() {
        let ws_client = make_ws_client();
        let (emitter, _rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-OPEN");
        state.register_context(test_context(cid));
        ws_client.cache_cloid_mapping(cloid_for("O-HER-OPEN"), cid);

        let report = make_status_report(Some("O-HER-OPEN"), "v-open", OrderStatus::Accepted);
        handle_execution_report(
            ExecutionReport::Order(report),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        assert_eq!(
            ws_client.get_cloid_mapping(&cloid_for("O-HER-OPEN")),
            Some(cid)
        );
    }

    #[rstest]
    fn test_handle_execution_report_tracked_accepted_emits_typed_event() {
        // A tracked open ACCEPTED must flow through the typed-event path,
        // NOT the raw report fallback. Catches a mutation that swaps the
        // branch polarity inside `handle_execution_report`.
        let ws_client = make_ws_client();
        let (emitter, mut rx) = test_emitter();
        let state = WsDispatchState::new();
        let mut pending_cloids: FifoCache<ClientOrderId, 10_000> = FifoCache::new();

        let cid = ClientOrderId::from("O-HER-ACC");
        state.register_context(test_context(cid));
        ws_client.cache_cloid_mapping(cloid_for("O-HER-ACC"), cid);

        let report = make_status_report(Some("O-HER-ACC"), "v-acc", OrderStatus::Accepted);
        handle_execution_report(
            ExecutionReport::Order(report),
            &state,
            &emitter,
            &ws_client,
            &make_http_client(),
            &mut pending_cloids,
            UnixNanos::default(),
        );

        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 1);
        assert!(
            matches!(events[0], ExecutionEvent::Order(OrderEventAny::Accepted(_))),
            "tracked accepted should route through the typed-event path",
        );
        assert_eq!(
            ws_client.get_cloid_mapping(&cloid_for("O-HER-ACC")),
            Some(cid)
        );
    }

    fn outcome_limit_order(id: &str, reduce_only: bool) -> OrderAny {
        outcome_limit_order_full(id, reduce_only, false, TimeInForce::Gtc)
    }

    fn outcome_limit_order_full(
        id: &str,
        reduce_only: bool,
        post_only: bool,
        time_in_force: TimeInForce,
    ) -> OrderAny {
        OrderAny::Limit(LimitOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            InstrumentId::from("1-YES-OUTCOME.HYPERLIQUID"),
            ClientOrderId::from(id),
            OrderSide::Buy,
            Quantity::from("1"),
            Price::from("0.5000"),
            time_in_force,
            None,
            post_only,
            reduce_only,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        ))
    }

    fn outcome_stop_order(id: &str) -> OrderAny {
        OrderAny::StopMarket(StopMarketOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            InstrumentId::from("1-YES-OUTCOME.HYPERLIQUID"),
            ClientOrderId::from(id),
            OrderSide::Sell,
            Quantity::from("1"),
            Price::from("0.4000"),
            TriggerType::LastPrice,
            TimeInForce::Gtc,
            None,
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        ))
    }

    fn perp_with_unsupported_symbol(id: &str) -> OrderAny {
        OrderAny::Limit(LimitOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            InstrumentId::from("BTC-USD-FOO.HYPERLIQUID"),
            ClientOrderId::from(id),
            OrderSide::Buy,
            Quantity::from("1"),
            Price::from("100.0"),
            TimeInForce::Gtc,
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        ))
    }

    #[rstest]
    fn test_validate_accepts_perp_limit_order() {
        let order = limit_order("O-VAL-PERP", false, None, None, None);
        validate_order_for_hyperliquid(&order).unwrap();
    }

    #[rstest]
    #[case::gtc_post_only(true, TimeInForce::Gtc)]
    #[case::gtc_taker(false, TimeInForce::Gtc)]
    #[case::ioc_post_only(true, TimeInForce::Ioc)]
    #[case::ioc_taker(false, TimeInForce::Ioc)]
    fn test_validate_accepts_outcome_limit_order(
        #[case] post_only: bool,
        #[case] time_in_force: TimeInForce,
    ) {
        let order = outcome_limit_order_full(
            "O-VAL-OUTCOME",
            /* reduce_only */ false,
            post_only,
            time_in_force,
        );
        validate_order_for_hyperliquid(&order).unwrap();
    }

    #[rstest]
    fn test_validate_rejects_outcome_reduce_only() {
        let order = outcome_limit_order("O-VAL-RO", true);
        let err = validate_order_for_hyperliquid(&order).unwrap_err();
        assert!(
            err.to_string().contains("Reduce-only is not supported"),
            "unexpected error: {err}",
        );
    }

    #[rstest]
    fn test_validate_rejects_outcome_trigger_order() {
        let order = outcome_stop_order("O-VAL-TRIG");
        let err = validate_order_for_hyperliquid(&order).unwrap_err();
        assert_eq!(err.to_string(), "UNSUPPORTED_ORDER_TYPE: STOP_MARKET");
    }

    #[rstest]
    fn test_validate_rejects_unsupported_symbol_suffix() {
        let order = perp_with_unsupported_symbol("O-VAL-BAD");
        let err = validate_order_for_hyperliquid(&order).unwrap_err();
        assert!(
            err.to_string()
                .contains("Unsupported instrument symbol format"),
            "unexpected error: {err}",
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_post_command_deadline_before_enqueue_is_not_sent() {
        let wallet = PrivateKeySigner::random();
        let key = Zeroizing::new(format!("{:#x}", wallet.to_bytes()));
        let signer = HyperliquidHttpClient::from_credentials(
            &key,
            None,
            HyperliquidEnvironment::Testnet,
            10,
            None,
        )
        .unwrap();
        let mut client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        client.set_post_timeout(std::time::Duration::ZERO);
        let action = HyperliquidExchangeAction::Cancel {
            cancels: Vec::new(),
            fast: None,
        };
        let failure = client
            .post_action_command(&signer, &action)
            .await
            .map_err(classify_post_failure)
            .unwrap_err();
        assert_eq!(failure, CommandFailure::not_sent("timeout"));
    }

    #[rstest]
    #[tokio::test]
    #[ignore = "live testnet rejection proof with disposable unfunded signer"]
    async fn live_testnet_unfunded_command_rejections() {
        let wallet = PrivateKeySigner::random();
        let key = Zeroizing::new(format!("{:#x}", wallet.to_bytes()));
        let signer = HyperliquidHttpClient::from_credentials(
            &key,
            None,
            HyperliquidEnvironment::Testnet,
            10,
            None,
        )
        .unwrap();
        let mut client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        client.set_post_timeout(std::time::Duration::from_secs(10));
        client.connect().await.unwrap();
        let actions = [
            HyperliquidExchangeAction::Order {
                orders: Vec::new(),
                grouping: HyperliquidExchangeGrouping::Na,
                builder: None,
            },
            HyperliquidExchangeAction::Cancel {
                cancels: vec![HyperliquidExchangeCancelOrderRequest { asset: 0, oid: 0 }],
                fast: None,
            },
        ];
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut outcomes = Vec::new();
            for action in &actions {
                outcomes.push(
                    client
                        .post_action_command(&signer, action)
                        .await
                        .map_err(classify_post_failure),
                );
            }
            outcomes
        })
        .await;
        client.disconnect().await.unwrap();
        for (index, outcome) in result.unwrap().into_iter().enumerate() {
            let failure = outcome.unwrap_err();
            let CommandFailure::VenueRejected(reason) = &failure else {
                panic!("Expected authoritative venue rejection, found {failure:?}");
            };
            let address = format!("{:#x}", wallet.address());
            assert_eq!(
                reason.to_lowercase(),
                format!("user or api wallet {address} does not exist."),
            );
            eprintln!(
                "Live action {index}: {}",
                reason
                    .to_lowercase()
                    .replace(&address, "<disposable-signer>")
            );

            if index == 1 {
                let (emitter, mut rx) = test_emitter();
                let entry = cancel_entry("O-LIVE-UNFUNDED", false);
                let ts = get_atomic_clock_realtime().get_time_ns();
                super::emit_cancel_failure(&emitter, &entry, failure.clone(), ts);
                let ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) =
                    rx.try_recv().unwrap()
                else {
                    panic!("Expected cancel rejection");
                };
                assert_eq!(event.reason.as_str(), reason);
                assert_eq!(event.trader_id, TraderId::from("TESTER-001"));
                assert_eq!(event.strategy_id, entry.strategy_id);
                assert_eq!(event.instrument_id, entry.instrument_id);
                assert_eq!(event.client_order_id, entry.client_order_id);
                assert_eq!(event.venue_order_id, entry.venue_order_id);
                assert_eq!(event.account_id, Some(AccountId::from("HYPERLIQUID-001")));
                assert_eq!(event.ts_event, ts);
                assert!(!event.reconciliation);
                assert_eq!(event.causation_id, None);
                assert!(rx.try_recv().is_err());
            }
        }
    }

    #[rstest]
    #[case::unexpected_stream_end(true)]
    #[case::requested_shutdown(false)]
    #[tokio::test]
    async fn test_execution_stream_end_after_restart(#[case] unexpected: bool) {
        let _capture = capture_logs().await;
        let clock: &'static AtomicTime =
            Box::leak(Box::new(AtomicTime::new(false, UnixNanos::default())));
        let app = Router::new()
            .route("/info", post(bootstrap_info))
            .route("/ws", get(|upgrade| bootstrap_ws(upgrade, false)))
            .with_state(clock);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let timeout = Duration::from_secs(5);

        let cache = Rc::new(RefCell::new(Cache::default()));

        let core = ExecutionClientCore::new(
            TraderId::from("TESTER-001"),
            *HYPERLIQUID_CLIENT_ID,
            *HYPERLIQUID_VENUE,
            OmsType::Netting,
            AccountId::from("HYPERLIQUID-001"),
            AccountType::Margin,
            None,
            cache.clone(),
        );

        let wallet = PrivateKeySigner::random();
        let key = Zeroizing::new(format!("{:#x}", wallet.to_bytes()));

        let config = HyperliquidExecutionClientConfig {
            private_key: Some(SecretString::from(key.to_string())),
            vault_address: Some(wallet.address().to_string()),
            environment: HyperliquidEnvironment::Testnet,
            base_url_http: Some(format!("http://{addr}/info")),
            base_url_ws: Some(format!("ws://{addr}/ws")),
            max_retries: 0,
            ..Default::default()
        };

        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        replace_exec_event_sender(sender);
        let mut client = HyperliquidExecutionClient::new(core, config).unwrap();
        client.instruments_pending.take();
        client.start().unwrap();

        let register_account = async {
            let ExecutionEvent::Account(state) = events.recv().await.unwrap() else {
                panic!("expected initial account state");
            };

            let account = AccountAny::Margin(MarginAccount::new(state, true));
            cache.borrow_mut().add_account(account).unwrap();
        };

        let (connected, ()) = tokio::time::timeout(timeout, async {
            tokio::join!(client.connect(), register_account)
        })
        .await
        .unwrap();

        connected.unwrap();
        wait_until_async(
            || async { client.ws_client.subscription_count() == 4 },
            timeout,
        )
        .await;
        client.disconnect().await.unwrap();
        assert!(!client.is_connected());

        client.connect().await.unwrap();
        assert!(client.is_connected());
        assert!(client.ws_client.is_active());

        if unexpected {
            end_transport(&client.ws_client, timeout).await;
        }

        client.disconnect().await.unwrap();
        server.abort();

        assert!(!client.is_connected());
        assert_eq!(
            captured_logs()
                .iter()
                .filter(|message| *message == "WebSocket stream ended unexpectedly")
                .count(),
            usize::from(unexpected),
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_reconnect_recovers_fills_during_account_bootstrap() {
        let frames: Value = load_test_data("ws_account_states.json");
        let time = frames["perp"]["data"]["clearinghouseState"]["time"]
            .as_u64()
            .unwrap();
        let ts_start = UnixNanos::from_millis(time);
        let clock: &'static AtomicTime = Box::leak(Box::new(AtomicTime::new(false, ts_start)));
        let app = Router::new()
            .route("/info", post(bootstrap_info))
            .route("/ws", get(|upgrade| bootstrap_ws(upgrade, true)))
            .with_state(clock);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let wallet = PrivateKeySigner::random();
        let key = Zeroizing::new(format!("{:#x}", wallet.to_bytes()));

        let core = ExecutionClientCore::new(
            TraderId::from("TESTER-001"),
            *HYPERLIQUID_CLIENT_ID,
            *HYPERLIQUID_VENUE,
            OmsType::Netting,
            AccountId::from("HYPERLIQUID-001"),
            AccountType::Margin,
            None,
            Rc::new(RefCell::new(Cache::default())),
        );

        let config = HyperliquidExecutionClientConfig {
            private_key: Some(SecretString::from(key.to_string())),
            environment: HyperliquidEnvironment::Testnet,
            base_url_http: Some(format!("http://{address}/info")),
            base_url_exchange: Some(format!("http://{address}/exchange")),
            base_url_ws: Some(format!("ws://{address}/ws")),
            max_retries: 0,
            ..Default::default()
        };

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::set_exec_event_sender(sender);
        let mut client = HyperliquidExecutionClient::new(core, config).unwrap();
        client.clock = clock;
        let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
        let defs = parse_perp_instruments(&meta, 0).unwrap();
        let instrument = create_instrument_from_def(&defs[0], ts_start).unwrap();
        client.http_client.cache_instrument(&instrument);
        client.ws_client.merge_instruments(&[instrument]);
        client.start().unwrap();
        client.start_ws_stream().await.unwrap();

        let fill = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = receiver
                    .recv()
                    .await
                    .expect("execution event channel closed");

                if let ExecutionEvent::Report(EngineExecutionReport::Fill(fill)) = event {
                    break fill;
                }
            }
        })
        .await
        .expect("reconnect must recover fills preceding bootstrap completion");

        assert_eq!(clock.get_time_ns(), ts_start + BOOTSTRAP_DELAY);
        assert_eq!(fill.instrument_id, InstrumentId::from(TEST_INSTRUMENT_ID));
        assert_eq!(fill.venue_order_id, VenueOrderId::from("101"));
        assert_eq!(fill.last_qty.as_decimal(), Decimal::new(1, 3));
        assert_eq!(fill.last_px.as_decimal(), Decimal::from(100_000));
        assert_eq!(fill.ts_event, ts_start);
        client.disconnect().await.unwrap();
        server.abort();
    }

    async fn bootstrap_info(
        State(clock): State<&'static AtomicTime>,
        Json(request): Json<Value>,
    ) -> Json<Value> {
        let frames: Value = load_test_data("ws_account_states.json");

        let response = match request["type"].as_str().unwrap_or_default() {
            "clearinghouseState" => {
                clock.increment_time(BOOTSTRAP_DELAY).unwrap();
                frames["perp"]["data"]["clearinghouseState"].clone()
            }
            "spotClearinghouseState" => frames["spot"]["data"]["spotState"].clone(),
            "userAbstraction" => Value::String("disabled".to_owned()),
            "userFills" => {
                let time = frames["perp"]["data"]["clearinghouseState"]["time"]
                    .as_u64()
                    .unwrap();
                let fill = btc_user_fill(101, "0xabc", time, "0x0000000000000000000000000000000a");
                serde_json::to_value(vec![fill]).unwrap()
            }
            _ => Value::Array(vec![]),
        };

        Json(response)
    }

    async fn bootstrap_ws(
        upgrade: WebSocketUpgrade,
        mut reconnect_on_user_events: bool,
    ) -> Response {
        upgrade.on_upgrade(move |mut socket| async move {
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                if request["method"] != "subscribe" {
                    continue;
                }

                let subscription = &request["subscription"];
                let response = json!({
                    "channel": "subscriptionResponse",
                    "data": { "method": "subscribe", "subscription": subscription },
                });
                socket
                    .send(Message::Text(response.to_string().into()))
                    .await
                    .unwrap();

                if reconnect_on_user_events && subscription["type"] == "userEvents" {
                    reconnect_on_user_events = false;
                    socket
                        .send(Message::Text(RECONNECTED.into()))
                        .await
                        .unwrap();
                }
            }
        })
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_overdue_cancel_drains_only_events_queued_at_deadline() {
        let mut fallback = super::CancelFallback::default();
        let cutoff = tokio::time::Instant::now();

        assert_eq!(fallback.cancel_cutoff(|| 2), None);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(
            fallback.cancel_cutoff(|| panic!("deadline already sampled")),
            None
        );
        assert_eq!(
            fallback.cancel_cutoff(|| panic!("deadline already sampled")),
            Some(cutoff),
        );
        assert_eq!(
            fallback.cancel_cutoff(|| 0),
            Some(tokio::time::Instant::now())
        );
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_overdue_cancel_waits_for_reconnect_notification() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route("/ws", get(|upgrade| bootstrap_ws(upgrade, true)));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let connected = Arc::new(tokio::sync::Notify::new());
        let (publish, publication) = std::sync::mpsc::sync_channel(1);
        let publication = parking_lot::Mutex::new(publication);
        let initial_connection = std::sync::atomic::AtomicBool::new(true);
        let sink = nautilus_network::SocketStateSink::new({
            let connected = connected.clone();
            move |state| {
                if state == nautilus_network::SocketState::Connected
                    && !initial_connection.swap(false, std::sync::atomic::Ordering::AcqRel)
                {
                    connected.notify_one();
                    let _ = publication.lock().recv_timeout(Duration::from_secs(10));
                }
            }
        });
        let mut ws_client = HyperliquidWebSocketClient::new(
            Some(format!("ws://{address}/ws")),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        )
        .with_state_sink(sink);
        ws_client.connect().await.unwrap();

        let state = WsDispatchState::new();
        let (emitter, _) = test_emitter();
        let cid = ClientOrderId::new("O-CANCEL-RECONNECTED");
        state.register_context(test_context(cid));
        let mut canceled = make_status_report(Some(cid.as_str()), "100", OrderStatus::Canceled);
        canceled.filled_qty = Quantity::from("0.00004");
        let outcome =
            super::dispatch_order_event(&canceled, &state, &emitter, UnixNanos::default());
        assert_eq!(outcome, super::DispatchOutcome::Skip);
        tokio::time::timeout(Duration::from_secs(10), state.wait_overdue_cancel())
            .await
            .unwrap();

        let mut cancel_fallback = super::CancelFallback {
            recovered_epoch: ws_client.active_connection_epoch(),
            ..super::CancelFallback::default()
        };
        assert_eq!(cancel_fallback.recovered_epoch, Some(0));
        assert!(ws_client.request_reconnect());
        tokio::time::timeout(Duration::from_secs(10), connected.notified())
            .await
            .unwrap();
        let active_epoch = ws_client.active_connection_epoch();
        let http_client =
            HyperliquidHttpClient::new(HyperliquidEnvironment::Testnet, 1, None).unwrap();
        let (follow_up_tx, mut follow_up_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut recovery_window = None;
        let overdue_before_notification = super::next_execution_event(
            &mut recovery_window,
            &mut super::InitialRecovery::default(),
            &mut cancel_fallback,
            &mut follow_up_rx,
            &mut ws_client,
            &http_client,
            &state,
        )
        .now_or_never();
        publish.send(()).unwrap();
        assert_eq!(active_epoch, Some(1));
        assert!(overdue_before_notification.is_none());

        let notification = tokio::time::timeout(
            Duration::from_secs(10),
            ws_client.next_event_with_reconnect_epoch(),
        )
        .await
        .unwrap();
        assert!(matches!(
            notification,
            Some((super::NautilusWsMessage::Reconnected, Some(1)))
        ));
        assert_eq!(
            state.take_overdue_cancels(tokio::time::Instant::now()),
            vec![canceled]
        );
        drop(follow_up_tx);
        ws_client.disconnect().await.unwrap();
        server.abort();
    }

    fn report_keys(reports: &[ExecutionReport]) -> Vec<String> {
        reports
            .iter()
            .map(|report| match report {
                ExecutionReport::Order(report) => format!("order {}", report.venue_order_id),
                ExecutionReport::Fill(report) => format!("fill {}", report.trade_id),
            })
            .collect()
    }

    fn start_recovery(
        state: &WsDispatchState,
        brackets: &StagedBracketState,
    ) -> super::InitialRecovery {
        let mut recovery = super::InitialRecovery::default();
        recovery.start(Box::pin(std::future::pending()), state, brackets);
        recovery
    }

    fn take_held(recovery: &mut super::InitialRecovery) -> Vec<String> {
        let mut reports = Vec::new();

        while recovery.read.is_none() && !recovery.queue.is_empty() {
            reports.extend(recovery.next_step());
        }

        report_keys(&reports)
    }

    fn release_cancel(state: &WsDispatchState, client_order_id: &str, leg: &str) {
        let cid = ClientOrderId::new(client_order_id);
        let venue_order_id = VenueOrderId::new(leg);
        state.register_context(test_context(cid));
        state.record_venue_order_id(cid, venue_order_id);
        let modify = state.mark_pending_modify(cid, venue_order_id, Quantity::from("0.0001"), None);
        let canceled = make_status_report(Some(client_order_id), leg, OrderStatus::Canceled);
        let (emitter, _) = test_emitter();
        let outcome = super::dispatch_order_event(&canceled, state, &emitter, UnixNanos::default());
        assert_eq!(outcome, super::DispatchOutcome::Skip);
        state.clear_modify_generation(&cid, modify);
    }

    #[rstest]
    #[case::not_open_at_reconnect(false, Some("100"), true, "101", &["fill T-1", "order 101"])]
    #[case::unbound(true, None, false, "100", &[])]
    #[case::bound_leg(true, Some("100"), false, "100", &["fill T-1"])]
    #[case::other_leg(true, Some("100"), false, "101", &[])]
    #[case::pending_modify(true, Some("100"), true, "100", &[])]
    fn test_initial_recovery_holds_reports_history_can_rebind(
        #[case] open_at_reconnect: bool,
        #[case] bound_leg: Option<&str>,
        #[case] pending_modify: bool,
        #[case] report_leg: &str,
        #[case] live: &[&str],
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-INITIAL");

        if open_at_reconnect {
            state.register_context(test_context(cid));
        }
        let mut recovery = start_recovery(&state, &StagedBracketState::default());
        // An order placed after the reconnect has no gap for history to fill
        state.register_context(test_context(cid));

        if let Some(leg) = bound_leg {
            state.record_venue_order_id(cid, VenueOrderId::new(leg));
        }

        if pending_modify {
            state.mark_pending_modify(
                cid,
                VenueOrderId::new("100"),
                Quantity::from("0.0002"),
                None,
            );
        }
        let mut reports = vec![
            ExecutionReport::Fill(make_fill_report(Some(cid.as_str()), report_leg, "T-1")),
            ExecutionReport::Order(make_status_report(
                Some(cid.as_str()),
                report_leg,
                OrderStatus::Canceled,
            )),
        ];
        let mut held = report_keys(&reports);
        held.retain(|key| !live.contains(&key.as_str()));

        recovery.hold(&mut reports, &state);
        recovery.finish_read();

        assert_eq!(report_keys(&reports), live);
        assert_eq!(take_held(&mut recovery), held);
    }

    #[rstest]
    fn test_initial_recovery_replays_held_reports_between_the_reads_they_arrived_between() {
        let state = WsDispatchState::new();
        let held_cid = ClientOrderId::new("O-HELD");
        let live_cid = ClientOrderId::new("O-LIVE");
        state.register_context(test_context(held_cid));
        state.register_context(test_context(live_cid));
        state.record_venue_order_id(held_cid, VenueOrderId::new("100"));
        state.record_venue_order_id(live_cid, VenueOrderId::new("200"));
        let mut recovery = start_recovery(&state, &StagedBracketState::default());

        // A bound-leg fill behind a held report of the same order keeps its place
        let mut reports = vec![
            ExecutionReport::Order(make_status_report(
                Some(held_cid.as_str()),
                "101",
                OrderStatus::Accepted,
            )),
            ExecutionReport::Fill(make_fill_report(Some(held_cid.as_str()), "100", "T-1")),
            ExecutionReport::Fill(make_fill_report(Some(live_cid.as_str()), "200", "T-2")),
            ExecutionReport::Order(make_status_report(None, "300", OrderStatus::Canceled)),
        ];
        recovery.hold(&mut reports, &state);
        assert_eq!(report_keys(&reports), ["fill T-2", "order 300"]);

        recovery.start(
            Box::pin(std::future::pending()),
            &state,
            &StagedBracketState::default(),
        );
        let mut reports = vec![ExecutionReport::Fill(make_fill_report(
            Some(held_cid.as_str()),
            "100",
            "T-3",
        ))];
        recovery.hold(&mut reports, &state);
        assert!(reports.is_empty());

        recovery.finish_read();
        assert_eq!(take_held(&mut recovery), ["order 101", "fill T-1"]);
        recovery.finish_read();
        assert_eq!(take_held(&mut recovery), ["fill T-3"]);

        let mut reports = vec![ExecutionReport::Order(make_status_report(
            Some(held_cid.as_str()),
            "102",
            OrderStatus::Accepted,
        ))];
        recovery.hold(&mut reports, &state);
        assert_eq!(report_keys(&reports), ["order 102"]);
    }

    #[rstest]
    #[case::trigger_order(OrderType::StopLimit, false)]
    #[case::bracket_leg(OrderType::Limit, true)]
    fn test_initial_recovery_holds_bound_leg_fills_of_orders_history_can_trigger_or_resize(
        #[case] order_type: OrderType,
        #[case] bracket_leg: bool,
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-TP");
        let mut context = test_context(cid);
        context.identity.order_type = order_type;
        state.register_context(context);
        state.record_venue_order_id(cid, VenueOrderId::new("100"));
        let mut brackets = StagedBracketState::default();
        if bracket_leg {
            brackets.restore_active(&[staged_child("O-TP", "O-SL")]);
        }
        let mut recovery = start_recovery(&state, &brackets);

        let mut reports = vec![ExecutionReport::Fill(make_fill_report(
            Some(cid.as_str()),
            "100",
            "T-1",
        ))];
        recovery.hold(&mut reports, &state);
        recovery.finish_read();

        assert!(reports.is_empty());
        assert_eq!(take_held(&mut recovery), ["fill T-1"]);
    }

    #[rstest]
    #[case::held_cancel(Some("100"), true, &["order 100", "fill T-1", "fill T-2"])]
    #[case::cancel_in_history(Some("100"), false, &["fill T-1", "fill T-2"])]
    #[case::unbound(None, false, &["fill T-1", "fill T-2"])]
    fn test_initial_recovery_holds_fill_without_cloid_behind_its_cancel(
        #[case] bound_leg: Option<&str>,
        #[case] cancel_streamed: bool,
        #[case] expected: &[&str],
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-PARTIAL");
        state.register_context(test_context(cid));

        if let Some(leg) = bound_leg {
            state.record_venue_order_id(cid, VenueOrderId::new(leg));
        }
        let mut recovery = start_recovery(&state, &StagedBracketState::default());

        let mut canceled = make_status_report(Some(cid.as_str()), "100", OrderStatus::Canceled);
        canceled.filled_qty = Quantity::from("0.00004");
        // Dispatch matches the first fill through the parked cancel, so it cannot overtake the
        // cancel, and the next fill on the leg cannot overtake it
        let mut reports = vec![
            ExecutionReport::Fill(make_fill_report(None, "100", "T-1")),
            ExecutionReport::Fill(make_fill_report(Some(cid.as_str()), "100", "T-2")),
        ];

        if cancel_streamed {
            reports.insert(0, ExecutionReport::Order(canceled));
        }
        recovery.hold(&mut reports, &state);
        recovery.finish_read();

        assert!(reports.is_empty());
        assert_eq!(take_held(&mut recovery), expected);
    }

    #[rstest]
    #[case::leg_bound_by_older_read(false)]
    #[case::order_placed_after_reconnect(true)]
    fn test_initial_recovery_keeps_fills_in_sequence_behind_unidentified_fill(
        #[case] placed_after_reconnect: bool,
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-PARTIAL");
        let leg = VenueOrderId::new("101");
        state.register_context(test_context(ClientOrderId::new("O-OPEN")));

        if !placed_after_reconnect {
            state.register_context(test_context(cid));
        }
        let mut recovery = start_recovery(&state, &StagedBracketState::default());
        recovery.start(
            Box::pin(std::future::pending()),
            &state,
            &StagedBracketState::default(),
        );

        if placed_after_reconnect {
            state.register_context(test_context(cid));
            state.record_venue_order_id(cid, leg);
        }
        let mut first = vec![ExecutionReport::Fill(make_fill_report(None, "101", "T-1"))];
        recovery.hold(&mut first, &state);
        recovery.finish_read();
        state.record_venue_order_id(cid, leg);
        assert!(take_held(&mut recovery).is_empty());
        let mut second = vec![ExecutionReport::Fill(make_fill_report(
            Some(cid.as_str()),
            "101",
            "T-2",
        ))];
        recovery.hold(&mut second, &state);
        recovery.finish_read();

        assert!(first.is_empty());
        assert!(second.is_empty());
        assert_eq!(take_held(&mut recovery), ["fill T-1", "fill T-2"]);
    }

    #[rstest]
    #[case::unidentified_fill(None)]
    #[case::fill_on_unbound_leg(Some("O-OPEN"))]
    fn test_initial_recovery_keeps_cancel_without_cloid_behind_held_fill(
        #[case] filled: Option<&str>,
    ) {
        let state = WsDispatchState::new();
        state.register_context(test_context(ClientOrderId::new("O-OPEN")));
        let mut recovery = start_recovery(&state, &StagedBracketState::default());
        let canceled =
            |leg| ExecutionReport::Order(make_status_report(None, leg, OrderStatus::Canceled));
        let mut reports = vec![
            ExecutionReport::Fill(make_fill_report(filled, "900", "T-1")),
            canceled("900"),
            canceled("901"),
        ];

        recovery.hold(&mut reports, &state);
        recovery.finish_read();

        assert_eq!(report_keys(&reports), ["order 901"]);
        assert_eq!(take_held(&mut recovery), ["fill T-1", "order 900"]);
    }

    #[rstest]
    fn test_initial_recovery_passes_fill_without_cloid_of_order_placed_after_reconnect() {
        let state = WsDispatchState::new();
        state.register_context(test_context(ClientOrderId::new("O-OPEN")));
        let mut recovery = start_recovery(&state, &StagedBracketState::default());
        let cid = ClientOrderId::new("O-NEW");
        state.register_context(test_context(cid));
        state.record_venue_order_id(cid, VenueOrderId::new("100"));
        let mut canceled = make_status_report(Some(cid.as_str()), "100", OrderStatus::Canceled);
        canceled.filled_qty = Quantity::from("0.00004");
        let (emitter, _) = test_emitter();
        super::dispatch_order_event(&canceled, &state, &emitter, UnixNanos::default());

        let mut reports = vec![ExecutionReport::Fill(make_fill_report(None, "100", "T-1"))];
        recovery.hold(&mut reports, &state);

        assert_eq!(report_keys(&reports), ["fill T-1"]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_initial_recovery_delivers_held_reports_after_stream_closes() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-CLOSED");
        state.register_context(test_context(cid));
        let window = super::RecoveryWindow {
            ts_start: UnixNanos::default(),
            epoch: 1,
        };
        let mut recovery_window = Some(window);
        let (finish_read, read) = tokio::sync::oneshot::channel();
        let mut recovery = super::InitialRecovery::default();
        recovery.start(
            Box::pin(async move { (read.await.unwrap(), window) }),
            &state,
            &StagedBracketState::default(),
        );
        recovery.hold(
            &mut vec![ExecutionReport::Order(make_status_report(
                Some(cid.as_str()),
                "100",
                OrderStatus::Canceled,
            ))],
            &state,
        );
        let mut fallback = super::CancelFallback::default();
        let http_client = make_http_client();
        let (_follow_up_tx, mut follow_up_rx) = tokio::sync::mpsc::unbounded_channel();
        // A client that never connected reads as a closed stream
        let mut ws_client = make_ws_client();
        let mut next_event = || {
            super::next_execution_event(
                &mut recovery_window,
                &mut recovery,
                &mut fallback,
                &mut follow_up_rx,
                &mut ws_client,
                &http_client,
                &state,
            )
            .now_or_never()
        };

        assert!(next_event().is_none(), "the closed stream ended recovery");
        finish_read
            .send(Err(anyhow::anyhow!("read failed")))
            .unwrap();
        let mut delivered = Vec::new();

        while let Some((super::NautilusWsMessage::ExecutionReports(reports), _)) =
            next_event().expect("recovery must finish once the read completes")
        {
            delivered.extend(report_keys(&reports));
        }

        assert_eq!(delivered, ["order 100"]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_initial_recovery_leaves_released_cancels_in_dispatch_state() {
        let state = WsDispatchState::new();
        let window = super::RecoveryWindow {
            ts_start: UnixNanos::default(),
            epoch: 1,
        };
        let mut recovery_window = Some(window);
        release_cancel(&state, "O-RELEASED", "100");
        let mut recovery = start_recovery(&state, &StagedBracketState::default());
        release_cancel(&state, "O-AFTER-RECONNECT", "200");
        let mut fallback = super::CancelFallback::default();
        let http_client = make_http_client();
        let (_follow_up_tx, mut follow_up_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut ws_client = make_ws_client();
        let mut next_event = || {
            super::next_execution_event(
                &mut recovery_window,
                &mut recovery,
                &mut fallback,
                &mut follow_up_rx,
                &mut ws_client,
                &http_client,
                &state,
            )
            .now_or_never()
            .map(|event| match event {
                Some((super::NautilusWsMessage::ExecutionReports(reports), _)) => {
                    report_keys(&reports)
                }
                event => panic!("expected execution reports: {event:?}"),
            })
        };

        assert_eq!(next_event(), Some(vec!["order 200".to_string()]));
        assert_eq!(next_event(), None);
        // A session that ends here drops its recovery state, but the client keeps the dispatch state
        let queued = state
            .recv_released_cancels(|_| true)
            .now_or_never()
            .unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].venue_order_id, VenueOrderId::new("100"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_released_cancels_go_before_each_held_message() {
        let state = WsDispatchState::new();
        let window = super::RecoveryWindow {
            ts_start: UnixNanos::default(),
            epoch: 1,
        };
        let mut recovery_window = Some(window);
        state.register_context(test_context(ClientOrderId::new("O-1")));
        let mut recovery = start_recovery(&state, &StagedBracketState::default());

        // The cancel identifies the first fill, so dispatch must see it before that fill
        for trade_id in ["T-1", "T-2"] {
            let fill = make_fill_report(None, "100", trade_id);
            recovery.hold(&mut vec![ExecutionReport::Fill(fill)], &state);
        }
        release_cancel(&state, "O-1", "100");
        recovery.finish_read();
        let mut fallback = super::CancelFallback::default();
        let http_client = make_http_client();
        let (_follow_up_tx, mut follow_up_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut ws_client = make_ws_client();
        let mut next_event = || {
            super::next_execution_event(
                &mut recovery_window,
                &mut recovery,
                &mut fallback,
                &mut follow_up_rx,
                &mut ws_client,
                &http_client,
                &state,
            )
            .now_or_never()
            .unwrap()
            .map(|(message, _)| match message {
                super::NautilusWsMessage::ExecutionReports(reports) => report_keys(&reports),
                message => panic!("expected execution reports: {message:?}"),
            })
        };

        assert_eq!(next_event(), Some(vec!["order 100".to_string()]));
        assert_eq!(next_event(), Some(vec!["fill T-1".to_string()]));
        // Dispatching a held message can release another cancel
        release_cancel(&state, "O-2", "200");
        assert_eq!(next_event(), Some(vec!["order 200".to_string()]));
        assert_eq!(next_event(), Some(vec!["fill T-2".to_string()]));
        assert_eq!(next_event(), None);
    }

    // Drives recovery for an order resting on leg 100 and records what dispatch makes of it
    struct RecoveryReplay {
        state: WsDispatchState,
        recovery: super::InitialRecovery,
        ws_client: HyperliquidWebSocketClient,
        http_client: HyperliquidHttpClient,
        follow_up_tx: tokio::sync::mpsc::UnboundedSender<super::RecoveryHistory>,
        follow_up_rx: tokio::sync::mpsc::UnboundedReceiver<super::RecoveryHistory>,
        epoch: u64,
    }

    impl RecoveryReplay {
        fn window(epoch: u64) -> super::RecoveryWindow {
            super::RecoveryWindow {
                ts_start: UnixNanos::default(),
                epoch,
            }
        }

        fn new() -> Self {
            let mut http_client = make_http_client();
            http_client.set_account_id(AccountId::from("HYPERLIQUID-001"));
            let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
            let defs = parse_perp_instruments(&meta, 0).unwrap();
            http_client.cache_instrument(
                &create_instrument_from_def(&defs[0], UnixNanos::default()).unwrap(),
            );
            let ws_client = make_ws_client();
            let cid = ClientOrderId::new(RECOVERED_ORDER);
            let cloid = Cloid::from_client_order_id(cid).to_hex();
            ws_client.cache_cloid_mapping(Ustr::from(&cloid), cid);
            let state = WsDispatchState::new();
            state.register_context(test_context(cid));
            state.record_venue_order_id(cid, VenueOrderId::new("100"));
            state.insert_accepted(cid);
            let (follow_up_tx, follow_up_rx) = tokio::sync::mpsc::unbounded_channel();
            Self {
                state,
                recovery: super::InitialRecovery::default(),
                ws_client,
                http_client,
                follow_up_tx,
                follow_up_rx,
                // Two earlier reconnects can still deliver their follow-ups
                epoch: 2,
            }
        }

        fn modify(&self, target: &str) -> u64 {
            self.state.mark_pending_modify(
                ClientOrderId::new(RECOVERED_ORDER),
                VenueOrderId::new("100"),
                Quantity::from(target),
                None,
            )
        }

        fn reconnect(
            &mut self,
            read: impl Future<Output = anyhow::Result<super::History>> + Send + 'static,
        ) {
            self.epoch += 1;
            let window = Self::window(self.epoch);
            self.recovery.start(
                Box::pin(async move { (read.await, window) }),
                &self.state,
                &StagedBracketState::default(),
            );
        }

        fn stream_status(&mut self, leg: &str, status: OrderStatus) {
            let report = make_status_report(Some(RECOVERED_ORDER), leg, status);
            let mut reports = vec![ExecutionReport::Order(report)];
            self.recovery.hold(&mut reports, &self.state);
            assert!(reports.is_empty(), "status did not wait for history");
        }

        fn follow_up(&self, epoch: u64, history: super::History) {
            self.follow_up_tx
                .send((Ok(history), Self::window(epoch)))
                .unwrap();
        }

        // A client that never connected reads as a closed stream, which ends the replay
        async fn run(mut self) -> Vec<String> {
            let (emitter, mut rx) = test_emitter();
            let mut recovery_window = Some(Self::window(self.epoch));
            let mut fallback = super::CancelFallback::default();
            let mut replayed = Vec::new();

            while let Some((super::NautilusWsMessage::ExecutionReports(reports), _)) =
                super::next_execution_event(
                    &mut recovery_window,
                    &mut self.recovery,
                    &mut fallback,
                    &mut self.follow_up_rx,
                    &mut self.ws_client,
                    &self.http_client,
                    &self.state,
                )
                .await
            {
                for mut report in reports {
                    super::resolve_fill_client_order_id(&mut report, &self.state);
                    let ts_init = UnixNanos::default();
                    let outcome = match &report {
                        ExecutionReport::Order(report) => {
                            super::dispatch_order_event(report, &self.state, &emitter, ts_init)
                        }
                        ExecutionReport::Fill(report) => {
                            super::dispatch_order_fill(report, &self.state, &emitter, ts_init)
                        }
                    };

                    if outcome == super::DispatchOutcome::External {
                        replayed.push(format!("external {}", report_keys(&[report])[0]));
                    }
                    replayed.extend(drain_events(&mut rx).iter().map(|event| match event {
                        ExecutionEvent::Order(OrderEventAny::Updated(event)) => {
                            format!(
                                "updated {} {}",
                                event.venue_order_id.unwrap(),
                                event.quantity
                            )
                        }
                        ExecutionEvent::Order(OrderEventAny::Filled(event)) => {
                            format!("filled {}", event.venue_order_id)
                        }
                        ExecutionEvent::Order(OrderEventAny::Canceled(event)) => {
                            format!("canceled {}", event.venue_order_id.unwrap())
                        }
                        event => panic!("unexpected event: {event:?}"),
                    }));
                }
            }

            replayed
        }
    }

    fn history_orders(legs: &[(u64, &str)]) -> super::History {
        let cloid = Cloid::from_client_order_id(ClientOrderId::new(RECOVERED_ORDER)).to_hex();
        let orders = legs
            .iter()
            .map(|(oid, status)| btc_order_entry(*oid, status, *oid, &cloid))
            .collect();
        (Ok(orders), Vec::new())
    }

    fn read_failed() -> anyhow::Result<super::History> {
        Err(anyhow::anyhow!("read failed"))
    }

    #[rstest]
    #[case::older_read("read")]
    #[case::stream("stream")]
    #[case::older_follow_up("follow-up")]
    #[tokio::test(start_paused = true)]
    async fn test_overlapping_recovery_keeps_modifies_on_their_own_legs(#[case] source: &str) {
        // The first modify's leg has rolled out of the history the newer read returns
        let mut replay = RecoveryReplay::new();
        replay.modify("0.0002");
        replay.modify("0.0003");
        let first_leg = || history_orders(&[(101, "open")]);
        let older = if source == "read" {
            Ok(first_leg())
        } else {
            read_failed()
        };
        replay.reconnect(async move {
            // A newer read that did not wait for this one would finish first
            tokio::time::sleep(Duration::from_secs(1)).await;
            older
        });

        match source {
            "stream" => replay.stream_status("101", OrderStatus::Accepted),
            "follow-up" => replay.follow_up(2, first_leg()),
            _ => {}
        }
        replay.reconnect(async { Ok(history_orders(&[(102, "open")])) });

        assert_eq!(
            replay.run().await,
            ["updated 101 0.0002", "updated 102 0.0003"]
        );
    }

    #[rstest]
    #[case::newest_read_fails(false)]
    #[case::newest_read_lags(true)]
    #[tokio::test]
    async fn test_every_older_follow_up_replays_ahead_of_old_leg_cancel(#[case] newest_lags: bool) {
        // Only the follow-up that finished first shows the leg that replaced the canceled one
        let mut replay = RecoveryReplay::new();
        replay.follow_up(2, history_orders(&[(100, "canceled"), (101, "open")]));
        replay.follow_up(1, history_orders(&[(100, "canceled")]));
        replay.reconnect(async { read_failed() });

        if newest_lags {
            replay.reconnect(async { Ok(history_orders(&[(100, "canceled")])) });
        } else {
            replay.stream_status("100", OrderStatus::Canceled);
        }

        assert_eq!(replay.run().await, ["updated 101 0.00200"]);
    }

    #[rstest]
    #[case::follow_up(false)]
    #[case::newer_read(true)]
    #[tokio::test]
    async fn test_cancel_released_during_recovery_identifies_recovered_fill(
        #[case] newer_read: bool,
    ) {
        let mut replay = RecoveryReplay::new();
        let modify = replay.modify("0.0002");
        let mut canceled = make_status_report(Some(RECOVERED_ORDER), "100", OrderStatus::Canceled);
        canceled.filled_qty = Quantity::from("0.00004");
        let (emitter, _) = test_emitter();
        super::dispatch_order_event(&canceled, &replay.state, &emitter, UnixNanos::default());
        replay.reconnect(async { read_failed() });
        replay
            .state
            .clear_modify_generation(&ClientOrderId::new(RECOVERED_ORDER), modify);
        let mut fill = btc_user_fill(100, "0xa1", 1, "");
        fill.cloid = None;
        fill.sz = rust_decimal_macros::dec!(0.00004);
        let history = (Ok(Vec::new()), vec![fill]);

        if newer_read {
            replay.reconnect(async { Ok(history) });
        } else {
            replay.follow_up(2, history);
        }

        assert_eq!(replay.run().await, ["filled 100", "canceled 100"]);
    }

    #[rstest]
    #[case::all(false, false)]
    #[case::spot_only(true, false)]
    #[case::spot_tracked_order(true, true)]
    fn test_reconnect_reports_from_history_returns_missed_events_oldest_first(
        #[case] spot_only: bool,
        #[case] tracked: bool,
    ) {
        let mut http_client = make_http_client();
        http_client.set_account_id(AccountId::from("HYPERLIQUID-001"));
        let meta: PerpMeta = load_test_data("http_meta_perp_sample.json");
        let defs = parse_perp_instruments(&meta, 0).unwrap();
        http_client
            .cache_instrument(&create_instrument_from_def(&defs[0], UnixNanos::default()).unwrap());
        let ws_client = make_ws_client();
        let dispatch_state = WsDispatchState::new();
        let filled_id = ClientOrderId::new("O-RECOVER-001");
        let accepted_id = ClientOrderId::new("O-RECOVER-002");
        let filled_cloid = Cloid::from_client_order_id(filled_id).to_hex();
        let accepted_cloid = Cloid::from_client_order_id(accepted_id).to_hex();
        let external_cloid = "0x0000000000000000000000000000000a";
        ws_client.cache_cloid_mapping(Ustr::from(&filled_cloid), filled_id);
        ws_client.cache_cloid_mapping(Ustr::from(&accepted_cloid), accepted_id);
        let start_ms = 1_700_000_000_000;
        dispatch_state.check_and_insert_trade(btc_fill_trade_id(1001, "0xa3", start_ms + 10));

        let fills = vec![
            btc_user_fill(1001, "0xa1", start_ms - 1, &filled_cloid),
            btc_user_fill(1001, "0xa2", start_ms + 20, &filled_cloid),
            btc_user_fill(1001, "0xa3", start_ms + 10, &filled_cloid),
            btc_user_fill(2002, "0xb1", start_ms, external_cloid),
        ];
        let mut filled_order = btc_order_entry(4004, "filled", start_ms + 30, &filled_cloid);
        filled_order.order.sz = Decimal::ZERO;

        let orders = vec![
            btc_order_entry(1001, "canceled", start_ms + 20, &filled_cloid),
            btc_order_entry(3003, "open", start_ms, &accepted_cloid),
            filled_order,
            btc_order_entry(5005, "canceled", start_ms + 40, external_cloid),
            btc_order_entry(6006, "canceled", start_ms - 1, &accepted_cloid),
            btc_order_entry(7010, "canceled", start_ms + 50, external_cloid),
            btc_order_entry(7009, "canceled", start_ms + 50, external_cloid),
            btc_order_entry(7008, "canceled", start_ms + 50, external_cloid),
            btc_order_entry(7007, "canceled", start_ms + 50, external_cloid),
        ];

        if spot_only {
            http_client
                .set_product_types(vec![HyperliquidProductType::Spot])
                .unwrap();
        }

        if tracked {
            dispatch_state.register_context(test_context(filled_id));
        }

        let reports = reconnect_reports_from_history(
            fills,
            orders,
            UnixNanos::from(start_ms * 1_000_000),
            &ws_client,
            &http_client,
            &dispatch_state,
        )
        .unwrap();

        if spot_only {
            assert!(reports.is_empty());
            return;
        }

        let summary: Vec<_> = reports
            .iter()
            .map(|report| match report {
                ExecutionReport::Order(report) => (
                    report.ts_last.as_millis(),
                    report.venue_order_id,
                    report.client_order_id,
                    Some(report.order_status),
                    None,
                ),
                ExecutionReport::Fill(report) => (
                    report.ts_event.as_millis(),
                    report.venue_order_id,
                    report.client_order_id,
                    None,
                    Some(report.trade_id),
                ),
            })
            .collect();

        assert_eq!(
            summary,
            vec![
                (
                    start_ms,
                    VenueOrderId::new("2002"),
                    None,
                    None,
                    Some(btc_fill_trade_id(2002, "0xb1", start_ms)),
                ),
                (
                    start_ms,
                    VenueOrderId::new("3003"),
                    Some(accepted_id),
                    Some(OrderStatus::Accepted),
                    None,
                ),
                (
                    start_ms + 20,
                    VenueOrderId::new("1001"),
                    Some(filled_id),
                    None,
                    Some(btc_fill_trade_id(1001, "0xa2", start_ms + 20)),
                ),
                (
                    start_ms + 20,
                    VenueOrderId::new("1001"),
                    Some(filled_id),
                    Some(OrderStatus::Canceled),
                    None,
                ),
                (
                    start_ms + 40,
                    VenueOrderId::new("5005"),
                    Some(ClientOrderId::new(external_cloid)),
                    Some(OrderStatus::Canceled),
                    None,
                ),
                (
                    start_ms + 50,
                    VenueOrderId::new("7007"),
                    Some(ClientOrderId::new(external_cloid)),
                    Some(OrderStatus::Canceled),
                    None,
                ),
                (
                    start_ms + 50,
                    VenueOrderId::new("7008"),
                    Some(ClientOrderId::new(external_cloid)),
                    Some(OrderStatus::Canceled),
                    None,
                ),
                (
                    start_ms + 50,
                    VenueOrderId::new("7009"),
                    Some(ClientOrderId::new(external_cloid)),
                    Some(OrderStatus::Canceled),
                    None,
                ),
                (
                    start_ms + 50,
                    VenueOrderId::new("7010"),
                    Some(ClientOrderId::new(external_cloid)),
                    Some(OrderStatus::Canceled),
                    None,
                ),
            ],
        );
    }

    #[rstest]
    fn test_execution_product_scope_reconnect_recovers_spot_reports() {
        let mut http_client = make_http_client();
        http_client.set_account_id(AccountId::from("HYPERLIQUID-001"));
        http_client
            .set_product_types(vec![HyperliquidProductType::Spot])
            .unwrap();
        let ws_client = make_ws_client();
        let dispatch_state = WsDispatchState::new();
        let cloid = "0x0000000000000000000000000000000a";
        let ts = 1_700_000_000_000;
        let mut fill = btc_user_fill(101, "0xabc", ts, cloid);
        fill.coin = Ustr::from("vntls:TOKEN");
        let mut order = btc_order_entry(101, "canceled", ts + 1, cloid);
        order.order.coin = fill.coin;
        let reports = reconnect_reports_from_history(
            vec![fill],
            vec![order],
            UnixNanos::from(ts * 1_000_000),
            &ws_client,
            &http_client,
            &dispatch_state,
        )
        .unwrap();

        assert_eq!(reports.len(), 2);
        assert!(
            matches!(&reports[0], ExecutionReport::Fill(report) if report.instrument_id.symbol.as_str().ends_with("-SPOT"))
        );
        assert!(
            matches!(&reports[1], ExecutionReport::Order(report) if report.instrument_id.symbol.as_str().ends_with("-SPOT"))
        );
    }

    #[rstest]
    fn test_ts_venue_reads_venue_time_not_receipt_time() {
        let mut order = make_status_report(None, "1001", OrderStatus::Accepted);
        order.ts_last = UnixNanos::from(1_000);
        order.ts_init = UnixNanos::from(9_000);
        let mut fill = make_fill_report(None, "1001", "T-1");
        fill.ts_event = UnixNanos::from(2_000);
        fill.ts_init = UnixNanos::from(9_000);

        assert_eq!(
            ts_venue(&ExecutionReport::Order(order)),
            UnixNanos::from(1_000)
        );
        assert_eq!(
            ts_venue(&ExecutionReport::Fill(fill)),
            UnixNanos::from(2_000)
        );
    }

    #[rstest]
    #[case::external_modify_chain_filled(
        true, Some("100"), vec![],
        vec![("100", OrderStatus::Canceled, 1, 2), ("101", OrderStatus::Canceled, 2, 3), ("102", OrderStatus::Filled, 3, 4)],
        vec![("101", OrderStatus::Accepted, 2, "0.0001", "0"), ("102", OrderStatus::Accepted, 3, "0.0001", "0"), ("102", OrderStatus::Filled, 4, "0.0001", "0.0001")],
        None,
    )]
    #[case::closed_bound_leg_keeps_pending_modify(
        true, Some("100"), vec![("100", "0.0002")],
        vec![("100", OrderStatus::Canceled, 1, 2)],
        vec![("100", OrderStatus::Canceled, 2, "0.0001", "0")],
        Some(("100", "0.0002")),
    )]
    #[case::failed_replacement_is_no_leg(
        true, Some("100"), vec![("100", "0.0002")],
        vec![("100", OrderStatus::Canceled, 1, 2), ("101", OrderStatus::Rejected, 2, 2)],
        vec![("100", OrderStatus::Canceled, 2, "0.0001", "0")],
        Some(("100", "0.0002")),
    )]
    #[case::open_unseen_replacement_is_its_own_opening(
        true, Some("100"), vec![("100", "0.0002")],
        vec![("100", OrderStatus::Canceled, 1, 2), ("101", OrderStatus::Accepted, 2, 2)],
        vec![("101", OrderStatus::Accepted, 2, "0.0001", "0")],
        Some(("100", "0.0002")),
    )]
    #[case::closed_unseen_replacement_opens_before_its_close(
        true, Some("100"), vec![("100", "0.0002")],
        vec![("100", OrderStatus::Canceled, 1, 2), ("101", OrderStatus::Canceled, 2, 3)],
        vec![("101", OrderStatus::Accepted, 2, "0.0001", "0"), ("101", OrderStatus::Canceled, 3, "0.0001", "0")],
        Some(("100", "0.0002")),
    )]
    #[case::each_unseen_leg_opens_in_turn(
        true, Some("100"), vec![("100", "0.0002"), ("100", "0.0003")],
        vec![("100", OrderStatus::Canceled, 1, 2), ("101", OrderStatus::Canceled, 2, 3), ("102", OrderStatus::Canceled, 3, 4)],
        vec![("101", OrderStatus::Accepted, 2, "0.0001", "0"), ("102", OrderStatus::Accepted, 3, "0.0001", "0"), ("102", OrderStatus::Canceled, 4, "0.0001", "0")],
        Some(("100", "0.0002")),
    )]
    #[case::triggered_unseen_replacement_opens_first(
        true, Some("100"), vec![],
        vec![("100", OrderStatus::Canceled, 1, 2), ("101", OrderStatus::Triggered, 2, 3)],
        vec![("101", OrderStatus::Accepted, 2, "0.0001", "0"), ("101", OrderStatus::Triggered, 3, "0.0001", "0")],
        None,
    )]
    #[case::binding_newer_than_history(
        true, Some("102"), vec![],
        vec![("100", OrderStatus::Canceled, 1, 2), ("101", OrderStatus::Canceled, 2, 3)],
        vec![("101", OrderStatus::Canceled, 3, "0.0001", "0")],
        None,
    )]
    #[case::untracked_order_passes_through(
        false, None, vec![],
        vec![("100", OrderStatus::Canceled, 1, 2), ("101", OrderStatus::Accepted, 2, 2)],
        vec![("100", OrderStatus::Canceled, 2, "0.0001", "0"), ("101", OrderStatus::Accepted, 2, "0.0001", "0")],
        None,
    )]
    fn test_resolve_order_legs(
        #[case] tracked: bool,
        #[case] bound_venue_order_id: Option<&str>,
        #[case] pending_modifies: Vec<(&str, &str)>,
        #[case] legs: Vec<(&str, OrderStatus, u64, u64)>,
        #[case] expected: Vec<(&str, OrderStatus, u64, &str, &str)>,
        #[case] front_modify_after: Option<(&str, &str)>,
    ) {
        let state = WsDispatchState::new();
        let client_order_id = ClientOrderId::new("O-LEGS");

        if tracked {
            state.register_context(test_context(client_order_id));
        }

        if let Some(voi) = bound_venue_order_id {
            state.record_venue_order_id(client_order_id, VenueOrderId::new(voi));
        }

        for (old_leg, target) in pending_modifies {
            state.mark_pending_modify(
                client_order_id,
                VenueOrderId::new(old_leg),
                Quantity::from(target),
                None,
            );
        }

        let reports = legs
            .into_iter()
            .map(|(voi, status, ts_accepted, ts_last)| {
                let mut report = make_status_report(Some("O-LEGS"), voi, status);
                report.ts_accepted = UnixNanos::from(ts_accepted);
                report.ts_last = UnixNanos::from(ts_last);

                if status == OrderStatus::Filled {
                    report.filled_qty = report.quantity;
                }

                report
            })
            .collect();

        let resolved: Vec<(String, OrderStatus, u64, String, String)> =
            resolve_order_legs(reports, &state)
                .iter()
                .map(|report| {
                    (
                        report.venue_order_id.to_string(),
                        report.order_status,
                        report.ts_last.as_u64(),
                        report.quantity.as_decimal().normalize().to_string(),
                        report.filled_qty.as_decimal().normalize().to_string(),
                    )
                })
                .collect();

        let expected: Vec<(String, OrderStatus, u64, String, String)> = expected
            .into_iter()
            .map(|(voi, status, ts_last, quantity, filled_qty)| {
                (
                    voi.to_string(),
                    status,
                    ts_last,
                    quantity.to_string(),
                    filled_qty.to_string(),
                )
            })
            .collect();

        let front_modify = state
            .pending_modify(&client_order_id)
            .zip(state.pending_modify_target_qty(&client_order_id))
            .map(|(old_leg, target)| {
                (
                    old_leg.to_string(),
                    target.as_decimal().normalize().to_string(),
                )
            });

        let front_modify_after =
            front_modify_after.map(|(old_leg, target)| (old_leg.to_string(), target.to_string()));

        assert_eq!(resolved, expected);
        assert_eq!(front_modify, front_modify_after);
    }

    fn btc_user_fill(oid: u64, hash: &str, time: u64, cloid: &str) -> HyperliquidFill {
        serde_json::from_value(serde_json::json!({
            "coin": "BTC",
            "px": "100000.0",
            "sz": "0.001",
            "side": "B",
            "time": time,
            "startPosition": "0.0",
            "dir": "Open Long",
            "closedPnl": "0.0",
            "hash": hash,
            "oid": oid,
            "crossed": false,
            "fee": "0.04",
            "tid": 1,
            "feeToken": "USDC",
            "cloid": cloid,
        }))
        .unwrap()
    }

    fn btc_order_entry(
        oid: u64,
        status: &str,
        status_timestamp: u64,
        cloid: &str,
    ) -> HyperliquidOrderStatusEntry {
        serde_json::from_value(serde_json::json!({
            "order": {
                "coin": "BTC",
                "side": "B",
                "limitPx": "100000.0",
                "sz": "0.002",
                "oid": oid,
                "timestamp": status_timestamp,
                "origSz": "0.002",
                "reduceOnly": false,
                "orderType": "Limit",
                "tif": "Gtc",
                "cloid": cloid,
            },
            "status": status,
            "statusTimestamp": status_timestamp,
        }))
        .unwrap()
    }

    fn btc_fill_trade_id(oid: u64, hash: &str, time: u64) -> TradeId {
        make_fill_trade_id(
            hash,
            oid,
            rust_decimal_macros::dec!(100000.0),
            rust_decimal_macros::dec!(0.001),
            time,
            rust_decimal_macros::dec!(0.0),
        )
    }
}
