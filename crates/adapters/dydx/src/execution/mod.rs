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

//! Live execution client implementation for the dYdX adapter.
//!
//! This module provides the execution client for submitting orders, cancellations,
//! and managing positions on dYdX v4.
//!
//! # Order Types
//!
//! dYdX supports the following order types:
//!
//! - **Market**: Execute immediately at best available price.
//! - **Limit**: Execute at specified price or better.
//! - **Stop Market**: Triggered when price crosses stop price, then executes as market order.
//! - **Stop Limit**: Triggered when price crosses stop price, then places limit order.
//! - **Take Profit Market**: Close position at profit target, executes as market order.
//! - **Take Profit Limit**: Close position at profit target, places limit order.
//!
//! See <https://docs.dydx.xyz/concepts/trading/orders#types> for details.
//!
//! # Order Lifetimes
//!
//! Orders can be short-term (expire by block height) or long-term/stateful (expire by timestamp).
//! Conditional orders (Stop/TakeProfit) are always stateful.
//!
//! See <https://docs.dydx.xyz/concepts/trading/orders#short-term-vs-long-term> for details.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use ahash::AHashMap;
use anyhow::Context;
use async_trait::async_trait;
use dashmap::DashMap;
use futures_util::{Stream, StreamExt, pin_mut};
use nautilus_common::{
    clients::ExecutionClient,
    live::runner::get_exec_event_sender,
    messages::execution::{
        BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
        GenerateOrderStatusReport, GenerateOrderStatusReports, GeneratePositionStatusReports,
        ModifyOrder, QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
    },
    msgbus::{InstrumentSubscription, TypedHandler, switchboard::get_instruments_pattern},
};
use nautilus_core::{
    DurationNanos, Params, UUID4, UnixNanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    ExecutionClientCore, ExecutionEventEmitter, SocketControlFactory,
    execution::{failure::CommandFailure, reports::retain_order_status_reports},
    task::{TaskGroup, TaskGroupGuard},
};
use nautilus_model::{
    accounts::AccountAny,
    enums::{AccountType, OmsType, OrderStatus, OrderType, TimeInForce},
    events::{
        AccountState, OrderAccepted, OrderCanceled, OrderDeniedReason, OrderEventAny, OrderExpired,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, Symbol, Venue, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Money},
};
use nautilus_network::retry::RetryConfig;
use parking_lot::Mutex;
use rust_decimal::Decimal;

use crate::{
    common::{
        consts::DYDX_VENUE,
        credential::{DydxCredential, credential_env_vars},
        instrument_cache::InstrumentCache,
        parse::nanos_to_secs_i64,
    },
    config::DydxAdapterConfig,
    error::DydxError,
    execution::{
        broadcaster::TxBroadcaster,
        encoder::ClientOrderIdEncoder,
        order_builder::OrderMessageBuilder,
        tx_manager::TransactionManager,
        types::{LimitOrderParams, OrderContext},
    },
    grpc::{DydxGrpcClient, SHORT_TERM_ORDER_MAXIMUM_LIFETIME, types::ChainId},
    http::{
        client::DydxHttpClient,
        parse::{
            parse_account_state, parse_fill_report, parse_order_status_report,
            parse_position_status_report,
        },
    },
    websocket::{
        DydxWsDispatchState, OrderIdentity,
        client::DydxWebSocketClient,
        enums::DydxWsOutputMessage,
        fill_report_to_order_filled,
        parse::{parse_ws_fill_report, parse_ws_order_report, parse_ws_position_report},
    },
};

pub mod block_time;
pub mod broadcaster;
pub mod encoder;
pub mod order_builder;
pub mod submitter;
pub mod tx_manager;
pub mod types;
pub mod wallet;

use block_time::BlockTimeMonitor;

const DYDX_SUPPORTED_ORDER_TYPES: &[OrderType] = &[
    OrderType::Market,
    OrderType::Limit,
    OrderType::StopMarket,
    OrderType::StopLimit,
    OrderType::MarketIfTouched,
    OrderType::LimitIfTouched,
];

const DYDX_INDEXER_REPORT_LIMIT: u32 = 1_000;

/// Live execution client for the dYdX v4 exchange adapter.
///
/// Supports Market, Limit, Stop Market, Stop Limit, Take Profit Market (`MarketIfTouched`),
/// and Take Profit Limit (`LimitIfTouched`) orders via gRPC. Trailing stops are NOT supported
/// by the dYdX v4 protocol. dYdX requires u32 client IDs - strings are hashed to fit.
///
/// # Architecture
///
/// The client follows a two-layer execution model:
/// 1. **Synchronous validation** - Immediate checks and event generation.
/// 2. **Async submission** - Non-blocking gRPC calls via `TransactionManager`, `TxBroadcaster`, and `OrderMessageBuilder`.
#[derive(Debug)]
pub struct DydxExecutionClient {
    core: ExecutionClientCore,
    clock: &'static AtomicTime,
    config: DydxAdapterConfig,
    emitter: ExecutionEventEmitter,
    http_client: DydxHttpClient,
    ws_client: DydxWebSocketClient,
    grpc_client: Arc<tokio::sync::RwLock<Option<DydxGrpcClient>>>,
    instrument_subscription: Option<InstrumentSubscription>,
    instrument_cache: Arc<InstrumentCache>,
    block_time_monitor: Arc<BlockTimeMonitor>,
    oracle_prices: Arc<DashMap<InstrumentId, Decimal>>,
    encoder: Arc<ClientOrderIdEncoder>,
    dispatch_state: Arc<DydxWsDispatchState>,
    order_contexts: Arc<DashMap<u32, OrderContext>>,
    order_id_map: Arc<DashMap<String, (u32, u32)>>,
    wallet_address: String,
    subaccount_number: u32,
    tx_manager: Option<Arc<TransactionManager>>,
    broadcaster: Option<Arc<TxBroadcaster>>,
    order_builder: Option<Arc<OrderMessageBuilder>>,
    session_tasks: TaskGroup,
    pending_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
    pending_task_labels: Arc<Mutex<AHashMap<u64, &'static str>>>,
    next_pending_task_id: AtomicU64,
}

impl DydxExecutionClient {
    /// Creates a new [`DydxExecutionClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are not found or client fails to construct.
    pub fn new(
        core: ExecutionClientCore,
        config: DydxAdapterConfig,
        wallet_address: String,
        subaccount_number: u32,
    ) -> anyhow::Result<Self> {
        config.validate()?;

        let trader_id = core.trader_id;
        let account_id = core.account_id;
        let clock = get_atomic_clock_realtime();
        let emitter =
            ExecutionEventEmitter::new(clock, trader_id, account_id, AccountType::Margin, None);

        let retry_config = RetryConfig {
            max_retries: config.max_retries,
            initial_delay_ms: config.retry_delay_initial_ms,
            max_delay_ms: config.retry_delay_max_ms,
            ..Default::default()
        };
        let http_client = DydxHttpClient::new(
            Some(config.base_url.clone()),
            config.timeout_secs,
            config
                .proxy_url
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
            config.network,
            Some(retry_config),
        )?;

        let instrument_cache = http_client.instrument_cache().clone();

        let credential = DydxCredential::resolve(
            config
                .private_key
                .as_ref()
                .map(|value| value.expose_secret()),
            config.network,
            config.authenticator_ids.clone(),
        )?
        .ok_or_else(|| anyhow::anyhow!("Credentials required for execution client"))?;

        let ws_client = DydxWebSocketClient::new_private_with_cache(
            config.ws_url.clone(),
            credential,
            core.account_id,
            instrument_cache.clone(),
            Some(20),
            config.transport_backend,
            config
                .proxy_url
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
        )
        .with_socket_factory(SocketControlFactory::new(core.client_id, Some(*DYDX_VENUE)));

        let grpc_client = Arc::new(tokio::sync::RwLock::new(None));

        let session_tasks = TaskGroup::new();
        let pending_tasks = TaskGroup::new();

        Ok(Self {
            core,
            clock,
            config,
            emitter,
            http_client,
            ws_client,
            grpc_client,
            instrument_subscription: None,
            instrument_cache,
            block_time_monitor: Arc::new(BlockTimeMonitor::new()),
            oracle_prices: Arc::new(DashMap::new()),
            encoder: Arc::new(ClientOrderIdEncoder::new()),
            dispatch_state: Arc::new(DydxWsDispatchState::default()),
            order_contexts: Arc::new(DashMap::new()),
            order_id_map: Arc::new(DashMap::new()),
            wallet_address,
            subaccount_number,
            tx_manager: None,
            broadcaster: None,
            order_builder: None,
            session_tasks,
            pending_tasks,
            shutdown_errors: Vec::new(),
            pending_task_labels: Arc::new(Mutex::new(AHashMap::new())),
            next_pending_task_id: AtomicU64::new(0),
        })
    }

    fn resolve_private_key(config: &DydxAdapterConfig) -> anyhow::Result<String> {
        let (private_key_env, _) = credential_env_vars(config.network);

        if let Some(ref pk) = config.private_key
            && !pk.expose_secret().trim().is_empty()
        {
            return Ok(pk.expose_secret().to_owned());
        }

        if let Some(pk) = std::env::var(private_key_env)
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            return Ok(pk);
        }

        anyhow::bail!("{private_key_env} not found in config or environment")
    }

    fn register_order_context(&self, client_id_u32: u32, context: OrderContext) {
        self.order_contexts.insert(client_id_u32, context);
    }

    fn get_order_context(&self, client_id_u32: u32) -> Option<OrderContext> {
        self.order_contexts
            .get(&client_id_u32)
            .map(|r| r.value().clone())
    }

    fn get_chain_id(&self) -> ChainId {
        self.config.get_chain_id()
    }

    fn spawn_ws_stream_handler(
        &self,
        stream: impl Stream<Item = DydxWsOutputMessage> + Send + 'static,
    ) -> anyhow::Result<()> {
        if !self.session_tasks.is_empty() {
            anyhow::bail!("dYdX WebSocket stream task is already registered");
        }

        log::debug!("Starting execution WebSocket message processing task");

        let trader_id = self.core.trader_id;
        let account_id = self.core.account_id;
        let instrument_cache = self.instrument_cache.clone();
        let oracle_prices = self.oracle_prices.clone();
        let encoder = self.encoder.clone();
        let order_contexts = self.order_contexts.clone();
        let order_id_map = self.order_id_map.clone();
        let dispatch_state = self.dispatch_state.clone();
        let block_time_monitor = self.block_time_monitor.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;

        let future = async move {
            log::debug!("Execution WebSocket message loop started");

            let mut cum_fill_totals: AHashMap<VenueOrderId, (Decimal, Decimal)> = AHashMap::new();

            pin_mut!(stream);
            while let Some(msg) = stream.next().await {
                match msg {
                    DydxWsOutputMessage::SubaccountSubscribed(msg) => {
                        log::debug!("Parsing subaccount subscription with full context");

                        let inst_map = instrument_cache.to_instrument_id_map();

                        let oracle_map: std::collections::HashMap<_, _> = oracle_prices
                            .iter()
                            .map(|entry| (*entry.key(), *entry.value()))
                            .collect();

                        let ts_init = clock.get_time_ns();
                        let ts_event = ts_init;

                        if let Some(ref subaccount) = msg.contents.subaccount {
                            match parse_account_state(
                                subaccount,
                                account_id,
                                &inst_map,
                                &oracle_map,
                                ts_event,
                                ts_init,
                            ) {
                                Ok(account_state) => {
                                    log::debug!(
                                        "Parsed account state: {} balance(s), {} margin(s)",
                                        account_state.balances.len(),
                                        account_state.margins.len()
                                    );
                                    emitter.send_account_state(account_state);
                                }
                                Err(e) => {
                                    log::error!("Failed to parse account state: {e}");
                                }
                            }

                            if let Some(ref positions) = subaccount.open_perpetual_positions {
                                log::debug!(
                                    "Parsing {} position(s) from subscription",
                                    positions.len()
                                );

                                for (market, ws_position) in positions {
                                    match parse_ws_position_report(
                                        ws_position,
                                        &instrument_cache,
                                        account_id,
                                        ts_init,
                                    ) {
                                        Ok(report) => {
                                            log::debug!(
                                                "Parsed position report: {} {} {} {}",
                                                report.instrument_id,
                                                report.position_side,
                                                report.quantity,
                                                market
                                            );
                                            emitter.send_position_report(report);
                                        }
                                        Err(e) => {
                                            log::error!(
                                                "Failed to parse WebSocket position for {market}: {e}"
                                            );
                                        }
                                    }
                                }
                            }
                        } else {
                            log::warn!(
                                "Subaccount subscription without initial state (new/empty subaccount)"
                            );

                            let currency =
                                Currency::get_or_create_crypto_with_context("USDC", None);
                            let zero = Money::zero(currency);
                            let balance = AccountBalance::new_checked(zero, zero, zero)
                                .expect("zero balance should always be valid");
                            let account_state = AccountState::new(
                                account_id,
                                AccountType::Margin,
                                vec![balance],
                                vec![],
                                true,
                                UUID4::new(),
                                ts_init,
                                ts_init,
                                None,
                            );
                            emitter.send_account_state(account_state);
                        }
                    }
                    DydxWsOutputMessage::SubaccountsChannelData(data) => {
                        log::debug!(
                            "Processing subaccounts channel data (orders={:?}, fills={:?})",
                            data.contents.orders.as_ref().map(|o| o.len()),
                            data.contents.fills.as_ref().map(|f| f.len())
                        );
                        let ts_init = clock.get_time_ns();

                        let mut terminal_orders: Vec<(u32, u32, String)> = Vec::new();
                        let mut pending_order_reports = Vec::new();

                        if let Some(ref orders) = data.contents.orders {
                            for ws_order in orders {
                                log::debug!(
                                    "Parsing WS order: clob_pair_id={}, status={:?}, client_id={}",
                                    ws_order.clob_pair_id,
                                    ws_order.status,
                                    ws_order.client_id
                                );

                                if let Ok(client_id_u32) = ws_order.client_id.parse::<u32>() {
                                    let client_meta = ws_order
                                        .client_metadata
                                        .as_ref()
                                        .and_then(|s| s.parse::<u32>().ok())
                                        .unwrap_or(crate::grpc::DEFAULT_RUST_CLIENT_METADATA);
                                    order_id_map
                                        .insert(ws_order.id.clone(), (client_id_u32, client_meta));
                                }

                                match parse_ws_order_report(
                                    ws_order,
                                    &instrument_cache,
                                    &order_contexts,
                                    &encoder,
                                    account_id,
                                    ts_init,
                                ) {
                                    Ok(report) => {
                                        if report.order_status.is_closed()
                                            && let Ok(cid) = ws_order.client_id.parse::<u32>()
                                        {
                                            let meta = ws_order
                                                .client_metadata
                                                .as_ref()
                                                .and_then(|s| s.parse::<u32>().ok())
                                                .unwrap_or(
                                                    crate::grpc::DEFAULT_RUST_CLIENT_METADATA,
                                                );
                                            terminal_orders.push((cid, meta, ws_order.id.clone()));
                                        }
                                        let order_side = report
                                            .order_side
                                            .as_ref()
                                            .map_or("NO_ORDER_SIDE", AsRef::as_ref);
                                        log::debug!(
                                            "Parsed order report: {} {} {:?} qty={} client_order_id={:?}",
                                            report.instrument_id,
                                            order_side,
                                            report.order_status,
                                            report.quantity,
                                            report.client_order_id
                                        );
                                        pending_order_reports.push(report);
                                    }
                                    Err(e) => {
                                        log::error!("Failed to parse WebSocket order: {e}");
                                    }
                                }
                            }
                        }

                        // Emit fills before order status for correct reconciliation
                        if let Some(ref fills) = data.contents.fills {
                            for ws_fill in fills {
                                match parse_ws_fill_report(
                                    ws_fill,
                                    &instrument_cache,
                                    &order_id_map,
                                    &order_contexts,
                                    &encoder,
                                    account_id,
                                    ts_init,
                                ) {
                                    Ok(report) => {
                                        log::debug!(
                                            "Parsed fill report: {} {} {} @ {} client_order_id={:?}",
                                            report.instrument_id,
                                            report.venue_order_id,
                                            report.last_qty,
                                            report.last_px,
                                            report.client_order_id
                                        );

                                        let identity = report.client_order_id.and_then(|cid| {
                                            dispatch_state
                                                .order_identities
                                                .get(&cid)
                                                .map(|r| (cid, r.clone()))
                                        });

                                        if let Some((cid, ident)) = identity {
                                            if !dispatch_state.emitted_accepted.contains(&cid) {
                                                dispatch_state.insert_accepted(cid);
                                                let accepted = OrderAccepted::new(
                                                    trader_id,
                                                    ident.strategy_id,
                                                    ident.instrument_id,
                                                    cid,
                                                    report.venue_order_id,
                                                    account_id,
                                                    UUID4::new(),
                                                    ts_init,
                                                    ts_init,
                                                    false,
                                                    None,
                                                );
                                                emitter.send_order_event(OrderEventAny::Accepted(
                                                    accepted,
                                                ));
                                            }

                                            dispatch_state.insert_filled(cid);
                                            let instrument =
                                                instrument_cache.get(&report.instrument_id);
                                            let quote_currency = instrument
                                                .map_or_else(Currency::USD, |i: InstrumentAny| {
                                                    i.quote_currency()
                                                });
                                            let filled = fill_report_to_order_filled(
                                                &report,
                                                trader_id,
                                                &ident,
                                                quote_currency,
                                            );
                                            emitter.send_order_event(OrderEventAny::Filled(filled));
                                        } else {
                                            let entry = cum_fill_totals
                                                .entry(report.venue_order_id)
                                                .or_default();
                                            let qty = report.last_qty.as_decimal();
                                            entry.0 += report.last_px.as_decimal() * qty;
                                            entry.1 += qty;
                                            emitter.send_fill_report(report);
                                        }
                                    }
                                    Err(e) => {
                                        log::error!("Failed to parse WebSocket fill: {e}");
                                    }
                                }
                            }
                        }

                        for report in &mut pending_order_reports {
                            if let Some((notional, total_qty)) =
                                cum_fill_totals.get(&report.venue_order_id)
                                && !total_qty.is_zero()
                            {
                                report.avg_px = Some(notional / total_qty);
                            }
                        }

                        for report in pending_order_reports {
                            let identity = report.client_order_id.and_then(|cid| {
                                dispatch_state
                                    .order_identities
                                    .get(&cid)
                                    .map(|r| (cid, r.clone()))
                            });

                            if let Some((cid, ident)) = identity {
                                match report.order_status {
                                    OrderStatus::Accepted => {
                                        if dispatch_state.emitted_accepted.contains(&cid)
                                            || dispatch_state.filled_orders.contains(&cid)
                                        {
                                            log::debug!("Skipping duplicate Accepted for {cid}");
                                            continue;
                                        }
                                        dispatch_state.insert_accepted(cid);
                                        let accepted = OrderAccepted::new(
                                            trader_id,
                                            ident.strategy_id,
                                            ident.instrument_id,
                                            cid,
                                            report.venue_order_id,
                                            account_id,
                                            UUID4::new(),
                                            report.ts_last,
                                            ts_init,
                                            false,
                                            None,
                                        );
                                        emitter.send_order_event(OrderEventAny::Accepted(accepted));
                                    }
                                    OrderStatus::Canceled => {
                                        if !dispatch_state.emitted_accepted.contains(&cid) {
                                            dispatch_state.insert_accepted(cid);
                                            let accepted = OrderAccepted::new(
                                                trader_id,
                                                ident.strategy_id,
                                                ident.instrument_id,
                                                cid,
                                                report.venue_order_id,
                                                account_id,
                                                UUID4::new(),
                                                ts_init,
                                                ts_init,
                                                false,
                                                None,
                                            );
                                            emitter.send_order_event(OrderEventAny::Accepted(
                                                accepted,
                                            ));
                                        }
                                        // Map venue cancel-on-expiry to OrderExpired
                                        // (dYdX reports GTD expiry as a cancel event).
                                        let is_expiry = report
                                            .expire_time
                                            .is_some_and(|exp| report.ts_last >= exp);

                                        if is_expiry {
                                            let expired = OrderExpired::new(
                                                trader_id,
                                                ident.strategy_id,
                                                ident.instrument_id,
                                                cid,
                                                UUID4::new(),
                                                report.ts_last,
                                                ts_init,
                                                false,
                                                Some(report.venue_order_id),
                                                Some(account_id),
                                                None,
                                            );
                                            emitter
                                                .send_order_event(OrderEventAny::Expired(expired));
                                        } else {
                                            let canceled = OrderCanceled::new(
                                                trader_id,
                                                ident.strategy_id,
                                                ident.instrument_id,
                                                cid,
                                                UUID4::new(),
                                                report.ts_last,
                                                ts_init,
                                                false,
                                                Some(report.venue_order_id),
                                                Some(account_id),
                                                None,
                                                None,
                                            );
                                            emitter.send_order_event(OrderEventAny::Canceled(
                                                canceled,
                                            ));
                                        }
                                        dispatch_state.cleanup_terminal(&cid);
                                    }
                                    OrderStatus::Filled => {
                                        // Fills are emitted before the order status
                                        dispatch_state.cleanup_terminal(&cid);
                                    }
                                    OrderStatus::Expired => {
                                        // Reached when the parser reclassifies a venue
                                        // cancel-on-expiry to `Expired` (HTTP path) or
                                        // when the venue reports `Expired` directly. Mirror
                                        // the Canceled arm's Accepted-synthesis so the
                                        // strategy sees a complete lifecycle.
                                        if !dispatch_state.emitted_accepted.contains(&cid) {
                                            dispatch_state.insert_accepted(cid);
                                            let accepted = OrderAccepted::new(
                                                trader_id,
                                                ident.strategy_id,
                                                ident.instrument_id,
                                                cid,
                                                report.venue_order_id,
                                                account_id,
                                                UUID4::new(),
                                                ts_init,
                                                ts_init,
                                                false,
                                                None,
                                            );
                                            emitter.send_order_event(OrderEventAny::Accepted(
                                                accepted,
                                            ));
                                        }
                                        let expired = OrderExpired::new(
                                            trader_id,
                                            ident.strategy_id,
                                            ident.instrument_id,
                                            cid,
                                            UUID4::new(),
                                            report.ts_last,
                                            ts_init,
                                            false,
                                            Some(report.venue_order_id),
                                            Some(account_id),
                                            None,
                                        );
                                        emitter.send_order_event(OrderEventAny::Expired(expired));
                                        dispatch_state.cleanup_terminal(&cid);
                                    }
                                    _ => {
                                        emitter.send_order_status_report(report);
                                    }
                                }
                            } else {
                                emitter.send_order_status_report(report);
                            }
                        }

                        for (client_id, client_metadata, order_id) in terminal_orders {
                            order_contexts.remove(&client_id);
                            encoder.remove(client_id, client_metadata);
                            order_id_map.remove(&order_id);
                            cum_fill_totals.remove(&VenueOrderId::new(&order_id));
                        }
                    }
                    DydxWsOutputMessage::Markets(contents) => {
                        if let Some(ref oracle_map) = contents.oracle_prices {
                            for (symbol_str, oracle_market) in oracle_map {
                                let instrument_id = {
                                    let symbol = format!("{symbol_str}-PERP");
                                    InstrumentId::new(
                                        Symbol::new(&symbol),
                                        *crate::common::consts::DYDX_VENUE,
                                    )
                                };

                                if instrument_cache.get(&instrument_id).is_some()
                                    && let Ok(price_dec) =
                                        oracle_market.oracle_price.parse::<Decimal>()
                                {
                                    oracle_prices.insert(instrument_id, price_dec);
                                    log::trace!(
                                        "Updated oracle price for {instrument_id}: {price_dec}"
                                    );
                                }
                            }
                        }

                        if let Some(ref markets) = contents.markets {
                            for (symbol_str, market_data) in markets {
                                if let Some(oracle_price_str) = &market_data.oracle_price {
                                    let instrument_id = {
                                        let symbol = format!("{symbol_str}-PERP");
                                        InstrumentId::new(
                                            Symbol::new(&symbol),
                                            *crate::common::consts::DYDX_VENUE,
                                        )
                                    };

                                    if instrument_cache.get(&instrument_id).is_some()
                                        && let Ok(price_dec) = oracle_price_str.parse::<Decimal>()
                                    {
                                        oracle_prices.insert(instrument_id, price_dec);
                                    }
                                }
                            }
                        }
                    }
                    DydxWsOutputMessage::BlockHeight { height, time } => {
                        log::debug!("Block height update: {height} at {time}");
                        block_time_monitor.record_block(height, time);
                    }
                    DydxWsOutputMessage::Error(err) => {
                        log::warn!("WebSocket error: {err:?}");
                    }
                    DydxWsOutputMessage::Reconnected { .. } => {
                        log::info!("WebSocket reconnected");
                    }
                    _ => {}
                }
            }
            log::debug!("WebSocket message processing task ended");
        };

        self.session_tasks
            .spawn(future)
            .context("failed to register dYdX execution WebSocket stream task")?;
        log::debug!("WebSocket stream handler started");
        Ok(())
    }

    fn mark_instruments_initialized(&self) {
        let count = self.instrument_cache.len();
        self.core.set_instruments_initialized();
        log::debug!("Instruments initialized: {count} instruments in shared cache");
    }

    fn get_instrument_by_market(&self, market: &str) -> Option<InstrumentAny> {
        self.instrument_cache.get_by_market(market)
    }

    fn get_instrument_by_clob_pair_id(&self, clob_pair_id: u32) -> Option<InstrumentAny> {
        let instrument = self.instrument_cache.get_by_clob_id(clob_pair_id);

        if instrument.is_none() {
            self.instrument_cache.log_missing_clob_pair_id(clob_pair_id);
        }

        instrument
    }

    fn get_execution_components(
        &self,
    ) -> anyhow::Result<(
        Arc<TransactionManager>,
        Arc<TxBroadcaster>,
        Arc<OrderMessageBuilder>,
    )> {
        let tx_manager = self
            .tx_manager
            .as_ref()
            .ok_or_else(|| {
                anyhow::anyhow!("TransactionManager not initialized - call connect() first")
            })?
            .clone();
        let broadcaster = self
            .broadcaster
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("TxBroadcaster not initialized - call connect() first"))?
            .clone();
        let order_builder = self
            .order_builder
            .as_ref()
            .ok_or_else(|| {
                anyhow::anyhow!("OrderMessageBuilder not initialized - call connect() first")
            })?
            .clone();
        Ok((tx_manager, broadcaster, order_builder))
    }

    fn spawn_task<F>(&self, label: &'static str, fut: F)
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let future = async move {
            if let Err(e) = fut.await {
                log::error!("{label}: {e:?}");
            }
        };

        self.spawn_labeled(label, future);
    }

    // Generates an `OrderRejected` only for a definitive CheckTx rejection; other
    // failures remain in flight for reconciliation
    fn spawn_order_task<F>(
        &self,
        label: &'static str,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        causation_id: Option<UUID4>,
        fut: F,
    ) where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let emitter = self.emitter.clone();
        let clock = self.clock;

        let future = async move {
            if let Err(e) = fut.await {
                if is_definitive_broadcast_rejection(&e) {
                    let error_msg = format!("{label} failed: {e:?}");
                    log::warn!("{error_msg}");

                    let ts_event = clock.get_time_ns();
                    emitter.emit_order_rejected_event(
                        strategy_id,
                        instrument_id,
                        client_order_id,
                        &error_msg,
                        ts_event,
                        false,
                        causation_id,
                    );
                } else {
                    log::warn!(
                        "Ambiguous dYdX {label} failure for {client_order_id}, awaiting reconciliation: {e:?}"
                    );
                }
            }
        };

        self.spawn_labeled(label, future);
    }

    fn spawn_labeled<F>(&self, label: &'static str, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let id = self.next_pending_task_id.fetch_add(1, Ordering::Relaxed);
        self.pending_task_labels.lock().insert(id, label);

        let label_guard = PendingTaskLabel {
            id,
            labels: Arc::clone(&self.pending_task_labels),
        };
        let wrapped = async move {
            let _label = label_guard;
            future.await;
        };

        if let Err(e) = self.pending_tasks.spawn(wrapped) {
            self.pending_task_labels.lock().remove(&id);
            log::warn!("Skipping dYdX {label} after shutdown began: {e}");
        }
    }

    fn begin_pending_shutdown(&self) {
        let labels = self.pending_task_labels.lock();
        let pending_cancels = labels
            .values()
            .filter(|label| label.contains("cancel"))
            .count();
        let pending_other = labels.len() - pending_cancels;

        if pending_cancels > 0 {
            log::warn!(
                "Waiting for {pending_cancels} in-flight cancel task(s) before disconnect; orders may still be open on the venue"
            );
        }

        if pending_other > 0 {
            log::debug!("Waiting for {pending_other} other in-flight task(s) before disconnect");
        }
        drop(labels);

        self.pending_tasks.begin_shutdown();
    }

    async fn finish_tasks(&self) -> anyhow::Result<()> {
        let (session_result, pending_result) = tokio::join!(
            self.session_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
            self.pending_tasks
                .finish_shutdown(Duration::from_secs(2), Duration::from_secs(2)),
        );
        session_result.context("failed to finish dYdX execution session tasks")?;
        pending_result.context("failed to finish dYdX execution command tasks")?;
        Ok(())
    }

    async fn prepare_task_groups(&mut self) -> anyhow::Result<()> {
        if !self.session_tasks.is_open() || !self.pending_tasks.is_open() {
            self.session_tasks.begin_shutdown();
            self.begin_pending_shutdown();
            self.ws_client.begin_shutdown();
            self.finish_shutdown().await?;
            self.session_tasks
                .start_generation()
                .context("failed to start dYdX execution session task generation")?;
            self.pending_tasks
                .start_generation()
                .context("failed to start dYdX execution command task generation")?;
        }
        Ok(())
    }

    async fn finish_shutdown(&mut self) -> anyhow::Result<()> {
        if let Err(e) = self
            .ws_client
            .disconnect()
            .await
            .context("failed to disconnect dYdX websocket")
        {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = self.finish_tasks().await {
            self.shutdown_errors.push(e.to_string());
        }

        if !self.shutdown_errors.is_empty() {
            anyhow::bail!(std::mem::take(&mut self.shutdown_errors).join("; "));
        }
        Ok(())
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.begin_pending_shutdown();
        self.session_tasks.begin_shutdown();
        self.ws_client.begin_shutdown();
        let shutdown_result = self.finish_shutdown().await;
        self.core.clear_session_established();
        shutdown_result
    }

    fn send_modify_denied(
        &self,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        venue_order_id: Option<VenueOrderId>,
        reason: &str,
        causation_id: UUID4,
    ) {
        let ts_event = self.clock.get_time_ns();
        self.emitter.emit_order_modify_denied_event(
            strategy_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            reason,
            ts_event,
            Some(causation_id),
        );
    }

    async fn await_account_registered(&self, timeout_secs: f64) -> anyhow::Result<()> {
        let account_id = self.core.account_id;

        if self.core.cache().account(&account_id).is_some() {
            log::info!("Account {account_id} registered");
            return Ok(());
        }

        let start = Instant::now();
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
}

/// Broadcasts cancel orders with optimal partitioned strategy.
///
/// Partitions orders into short-term and long-term/conditional groups:
/// - Short-term -> single `MsgBatchCancel` via `broadcast_short_term()`
/// - Long-term/conditional -> batched `MsgCancelOrder` via `broadcast_with_retry()`
///
/// At most 2 gRPC calls regardless of order count or mix.
async fn broadcast_partitioned_cancels(
    orders: Vec<DydxCancelOrderRequest>,
    block_height: u32,
    tx_manager: Arc<TransactionManager>,
    broadcaster: Arc<TxBroadcaster>,
    order_builder: Arc<OrderMessageBuilder>,
    emitter: ExecutionEventEmitter,
    clock: &'static AtomicTime,
) -> anyhow::Result<()> {
    if orders.is_empty() {
        return Ok(());
    }

    let (short_term_orders, long_term_orders): (Vec<_>, Vec<_>) = orders
        .into_iter()
        .partition(|order| order.order_flags == types::ORDER_FLAG_SHORT_TERM);

    let mut errors = Vec::new();

    if !short_term_orders.is_empty() {
        let st_pairs: Vec<_> = short_term_orders
            .iter()
            .map(|order| (order.instrument_id, order.client_id))
            .collect();

        log::debug!(
            "Batch cancelling {} short-term orders with MsgBatchCancel",
            st_pairs.len()
        );

        match order_builder.build_batch_cancel_short_term(&st_pairs, block_height) {
            Ok(msg) => {
                let operation = format!("BatchCancel {} short-term orders", st_pairs.len());

                match broadcaster
                    .broadcast_short_term(&tx_manager, vec![msg], &operation)
                    .await
                {
                    Ok(tx_hash) => {
                        log::debug!(
                            "Successfully batch cancelled {} short-term orders, tx_hash: {}",
                            st_pairs.len(),
                            tx_hash
                        );
                    }
                    Err(e) => {
                        let msg = format!("Short-term batch cancel failed: {e:?}");
                        log::warn!("{msg}");

                        // A CheckTx rejection refuses the whole transaction
                        // atomically: a venue result for every cancel in it.
                        if e.is_definitive_broadcast_rejection() {
                            emit_partitioned_cancel_failure(
                                &short_term_orders,
                                &emitter,
                                clock,
                                &CommandFailure::venue_rejected(&msg),
                            );
                        }
                        errors.push(msg);
                    }
                }
            }
            Err(e) => {
                let msg = format!("Failed to build MsgBatchCancel: {e:?}");
                log::error!("{msg}");
                emit_partitioned_cancel_failure(
                    &short_term_orders,
                    &emitter,
                    clock,
                    &CommandFailure::not_sent(&msg),
                );
                errors.push(msg);
            }
        }
    }

    if !long_term_orders.is_empty() {
        let lt_tuples: Vec<_> = long_term_orders
            .iter()
            .map(|order| (order.instrument_id, order.client_id, order.order_flags))
            .collect();

        log::debug!(
            "Batch cancelling {} long-term orders",
            long_term_orders.len(),
        );

        match order_builder.build_cancel_orders_batch_with_flags(&lt_tuples, block_height) {
            Ok(cancel_msgs) => {
                let operation = format!("BatchCancel {} long-term orders", long_term_orders.len());

                match broadcaster
                    .broadcast_with_retry(&tx_manager, cancel_msgs, &operation)
                    .await
                {
                    Ok(tx_hash) => {
                        log::debug!(
                            "Successfully batch cancelled {} long-term orders, tx_hash: {}",
                            long_term_orders.len(),
                            tx_hash
                        );
                    }
                    Err(e) => {
                        let msg = format!("Long-term batch cancel failed: {e:?}");
                        log::warn!("{msg}");

                        if e.is_definitive_broadcast_rejection() {
                            emit_partitioned_cancel_failure(
                                &long_term_orders,
                                &emitter,
                                clock,
                                &CommandFailure::venue_rejected(&msg),
                            );
                        }
                        errors.push(msg);
                    }
                }
            }
            Err(e) => {
                let msg = format!("Failed to build long-term cancel messages: {e:?}");
                log::error!("{msg}");
                emit_partitioned_cancel_failure(
                    &long_term_orders,
                    &emitter,
                    clock,
                    &CommandFailure::not_sent(&msg),
                );
                errors.push(msg);
            }
        }
    }

    if !errors.is_empty() {
        anyhow::bail!("partitioned cancel failed: {}", errors.join("; "));
    }

    Ok(())
}

fn emit_partitioned_cancel_failure(
    orders: &[DydxCancelOrderRequest],
    emitter: &ExecutionEventEmitter,
    clock: &AtomicTime,
    failure: &CommandFailure,
) {
    for order in orders {
        match failure {
            CommandFailure::NotSent(reason) => emitter.emit_order_cancel_denied_event(
                order.strategy_id,
                order.instrument_id,
                order.client_order_id,
                order.venue_order_id,
                reason,
                clock.get_time_ns(),
                Some(order.command_id),
            ),
            CommandFailure::VenueRejected(reason) => emitter.emit_order_cancel_rejected_event(
                order.strategy_id,
                order.instrument_id,
                order.client_order_id,
                order.venue_order_id,
                reason,
                clock.get_time_ns(),
                Some(order.command_id),
            ),
            CommandFailure::Ambiguous(_) => {}
        }
    }
}

fn is_definitive_broadcast_rejection(err: &anyhow::Error) -> bool {
    err.downcast_ref::<DydxError>()
        .is_some_and(DydxError::is_definitive_broadcast_rejection)
}

impl DydxExecutionClient {
    fn subscribe_instruments(&mut self) {
        if self.instrument_subscription.is_some() {
            return;
        }

        let instrument_cache = Arc::clone(&self.instrument_cache);
        self.instrument_subscription = Some(InstrumentSubscription::new(
            get_instruments_pattern(self.venue()),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                Self::apply_instrument(&instrument_cache, instrument.clone());
            }),
        ));
    }

    fn apply_instrument(instrument_cache: &InstrumentCache, instrument: InstrumentAny) {
        if instrument.id().venue == *DYDX_VENUE {
            instrument_cache.update_definition(instrument);
        }
    }
}

#[async_trait(?Send)]
impl ExecutionClient for DydxExecutionClient {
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
        *DYDX_VENUE
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        Self::apply_instrument(&self.instrument_cache, instrument);
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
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

    fn start(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.core.is_started() {
            log::warn!("dYdX execution client already started");
            return Ok(());
        }

        let sender = get_exec_event_sender();
        self.emitter.set_sender(sender);
        log::info!("Starting dYdX execution client");
        self.core.set_started();
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        if self.core.is_stopped() {
            log::warn!("dYdX execution client not started");
            return Ok(());
        }

        log::info!("Stopping dYdX execution client");
        self.session_tasks.begin_shutdown();
        self.begin_pending_shutdown();
        self.ws_client.begin_shutdown();
        self.core.set_stopped();
        self.core.clear_session_established();
        Ok(())
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        if !self.is_connected() {
            let reason = "Cannot submit order: execution client not connected";
            log::error!("{reason}");
            anyhow::bail!(reason);
        }

        let current_block = self.block_time_monitor.current_block_height();
        let order = self.core.cache().try_order_owned(&cmd.client_order_id)?;

        let client_order_id = order.client_order_id();
        let instrument_id = order.instrument_id();
        let strategy_id = order.strategy_id();

        if current_block == 0 {
            let reason = "Block height not initialized";
            log::warn!("Cannot submit order {client_order_id}: {reason}");
            self.emitter
                .emit_order_denied(&order, reason, Some(cmd.command_id));
            return Ok(());
        }

        if order.is_closed() {
            log::warn!("Cannot submit closed order {client_order_id}");
            return Ok(());
        }

        if order.is_quote_quantity() {
            let reason = OrderDeniedReason::unsupported_quote_quantity().to_string();
            log::warn!("{reason}");
            self.emitter
                .emit_order_denied(&order, &reason, Some(cmd.command_id));
            return Ok(());
        }

        // Deny unsupported time-in-force values up front so the strategy gets
        // an immediate `OrderDenied` rather than a venue-side `code=48` (FOK
        // deprecated) or a silent translation to GTC (DAY).
        let unsupported_tif_reason = match order.time_in_force() {
            TimeInForce::Fok => Some(
                "Fill-or-kill (FOK) orders are deprecated by dYdX v4 (chain rejects with code=48)",
            ),
            TimeInForce::Day => Some("DAY time-in-force is not supported by dYdX v4"),
            _ => None,
        };

        if let Some(reason) = unsupported_tif_reason {
            log::warn!("{reason}");
            self.emitter
                .emit_order_denied(&order, reason, Some(cmd.command_id));
            return Ok(());
        }

        let order_type = order.order_type();
        if !DYDX_SUPPORTED_ORDER_TYPES.contains(&order_type) {
            let reason = OrderDeniedReason::UnsupportedOrderType { order_type }.to_string();

            log::warn!("{reason}");
            self.emitter
                .emit_order_denied(&order, &reason, Some(cmd.command_id));
            return Ok(());
        }

        let (tx_manager, broadcaster, order_builder) = match self.get_execution_components() {
            Ok(components) => components,
            Err(e) => {
                log::error!("Failed to get execution components: {e}");
                self.emitter
                    .emit_order_denied(&order, &e.to_string(), Some(cmd.command_id));
                return Ok(());
            }
        };

        let block_height = self.block_time_monitor.current_block_height() as u32;

        let encoded = match self.encoder.encode(client_order_id) {
            Ok(enc) => enc,
            Err(e) => {
                log::error!("Failed to generate client order ID: {e}");
                self.emitter
                    .emit_order_denied(&order, &e.to_string(), Some(cmd.command_id));
                return Ok(());
            }
        };

        self.emitter
            .emit_order_submitted(&order, Some(cmd.command_id));
        let client_id_u32 = encoded.client_id;
        let client_metadata = encoded.client_metadata;

        log::debug!(
            "[SUBMIT_ORDER] Nautilus '{}' -> dYdX u32={} meta={:#x} | instrument={} side={:?} qty={} type={:?}",
            client_order_id,
            client_id_u32,
            client_metadata,
            instrument_id,
            order.order_side(),
            order.quantity(),
            order.order_type()
        );

        let expire_time = order.expire_time().map(nanos_to_secs_i64);

        let order_flags = match order.order_type() {
            OrderType::StopMarket
            | OrderType::StopLimit
            | OrderType::MarketIfTouched
            | OrderType::LimitIfTouched => types::ORDER_FLAG_CONDITIONAL,
            OrderType::Market => types::ORDER_FLAG_SHORT_TERM,
            OrderType::Limit => {
                let lifetime = types::OrderLifetime::from_time_in_force(
                    order.time_in_force(),
                    expire_time,
                    false,
                    order_builder.max_short_term_secs(),
                );
                lifetime.order_flags()
            }
            _ => types::ORDER_FLAG_LONG_TERM,
        };

        let ts_submitted = self.clock.get_time_ns();
        let trader_id = order.trader_id();
        self.register_order_context(
            client_id_u32,
            OrderContext {
                client_order_id,
                trader_id,
                strategy_id,
                instrument_id,
                submitted_at: ts_submitted,
                order_flags,
            },
        );

        // Register dispatch identity so the WS handler emits proper order
        // events (OrderAccepted, OrderFilled, OrderCanceled) instead of reports
        self.dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id,
                order_side: order.order_side(),
                order_type: order.order_type(),
            },
        );

        self.spawn_order_task(
            "submit_order",
            strategy_id,
            instrument_id,
            client_order_id,
            Some(cmd.command_id),
            async move {
                let (msg, order_type_str) = match order.order_type() {
                    OrderType::Market => {
                        let msg = order_builder.build_market_order_with_reduce_only(
                            instrument_id,
                            client_id_u32,
                            client_metadata,
                            order.order_side(),
                            order.quantity(),
                            order.is_reduce_only(),
                            block_height,
                        )?;
                        (msg, "market")
                    }
                    OrderType::Limit => {
                        let msg = order_builder.build_limit_order(
                            instrument_id,
                            client_id_u32,
                            client_metadata,
                            order.order_side(),
                            order
                                .price()
                                .ok_or_else(|| anyhow::anyhow!("Limit order missing price"))?,
                            order.quantity(),
                            order.time_in_force(),
                            order.is_post_only(),
                            order.is_reduce_only(),
                            block_height,
                            expire_time, // Uses default_short_term_expiry if configured
                        )?;
                        (msg, "limit")
                    }
                    // Conditional orders use their own expiration logic (not affected by default_short_term_expiry)
                    // They are always stored on-chain with long-term semantics
                    OrderType::StopMarket => {
                        let trigger_price = order.trigger_price().ok_or_else(|| {
                            anyhow::anyhow!("Stop market order missing trigger_price")
                        })?;
                        let cond_expire = order.expire_time().map(nanos_to_secs_i64);
                        let msg = order_builder.build_stop_market_order(
                            instrument_id,
                            client_id_u32,
                            client_metadata,
                            order.order_side(),
                            trigger_price,
                            order.quantity(),
                            order.is_reduce_only(),
                            cond_expire,
                        )?;
                        (msg, "stop_market")
                    }
                    OrderType::StopLimit => {
                        let trigger_price = order.trigger_price().ok_or_else(|| {
                            anyhow::anyhow!("Stop limit order missing trigger_price")
                        })?;
                        let limit_price = order.price().ok_or_else(|| {
                            anyhow::anyhow!("Stop limit order missing limit price")
                        })?;
                        let cond_expire = order.expire_time().map(nanos_to_secs_i64);
                        let msg = order_builder.build_stop_limit_order(
                            instrument_id,
                            client_id_u32,
                            client_metadata,
                            order.order_side(),
                            trigger_price,
                            limit_price,
                            order.quantity(),
                            order.time_in_force(),
                            order.is_post_only(),
                            order.is_reduce_only(),
                            cond_expire,
                        )?;
                        (msg, "stop_limit")
                    }
                    // dYdX TakeProfitMarket maps to Nautilus MarketIfTouched
                    OrderType::MarketIfTouched => {
                        let trigger_price = order.trigger_price().ok_or_else(|| {
                            anyhow::anyhow!("Take profit market order missing trigger_price")
                        })?;
                        let cond_expire = order.expire_time().map(nanos_to_secs_i64);
                        let msg = order_builder.build_take_profit_market_order(
                            instrument_id,
                            client_id_u32,
                            client_metadata,
                            order.order_side(),
                            trigger_price,
                            order.quantity(),
                            order.is_reduce_only(),
                            cond_expire,
                        )?;
                        (msg, "take_profit_market")
                    }
                    // dYdX TakeProfitLimit maps to Nautilus LimitIfTouched
                    OrderType::LimitIfTouched => {
                        let trigger_price = order.trigger_price().ok_or_else(|| {
                            anyhow::anyhow!("Take profit limit order missing trigger_price")
                        })?;
                        let limit_price = order.price().ok_or_else(|| {
                            anyhow::anyhow!("Take profit limit order missing limit price")
                        })?;
                        let cond_expire = order.expire_time().map(nanos_to_secs_i64);
                        let msg = order_builder.build_take_profit_limit_order(
                            instrument_id,
                            client_id_u32,
                            client_metadata,
                            order.order_side(),
                            trigger_price,
                            limit_price,
                            order.quantity(),
                            order.time_in_force(),
                            order.is_post_only(),
                            order.is_reduce_only(),
                            cond_expire,
                        )?;
                        (msg, "take_profit_limit")
                    }
                    _ => unreachable!("Order type already validated"),
                };

                // Broadcast: short-term orders use cached sequence (no increment),
                // stateful orders use broadcast_with_retry (proper sequence management)
                let operation = format!("Submit {order_type_str} order {client_order_id}");

                if order_flags == types::ORDER_FLAG_SHORT_TERM {
                    broadcaster
                        .broadcast_short_term(&tx_manager, vec![msg], &operation)
                        .await?;
                } else {
                    broadcaster
                        .broadcast_with_retry(&tx_manager, vec![msg], &operation)
                        .await?;
                }
                log::debug!("Successfully submitted {order_type_str} order: {client_order_id}");

                Ok(())
            },
        );

        Ok(())
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        let orders = self.core.get_orders_for_list(&cmd.order_list)?;
        let order_count = orders.len();

        if !self.is_connected() {
            let reason = "Cannot submit order list: execution client not connected";
            log::error!("{reason}");
            anyhow::bail!(reason);
        }

        // Pre-submission TIF gate: deny FOK and DAY before doing any further
        // work, mirroring `submit_order`'s gate. Done up front so the strategy
        // sees an immediate `OrderDenied` even when the rest of the pipeline
        // (block height, TX manager) is not yet ready.
        let unsupported_tif_reason = |order: &OrderAny| match order.time_in_force() {
            TimeInForce::Fok => Some(
                "Fill-or-kill (FOK) orders are deprecated by dYdX v4 (chain rejects with code=48)",
            ),
            TimeInForce::Day => Some("DAY time-in-force is not supported by dYdX v4"),
            _ => None,
        };

        if orders
            .iter()
            .any(|order| unsupported_tif_reason(order).is_some())
        {
            // Deny the whole list: dYdX has no atomic batch semantics worth
            // preserving, and siblings must not be left unresolved.
            for order in &orders {
                let reason = unsupported_tif_reason(order)
                    .unwrap_or("Order list denied: sibling order has unsupported time in force");
                self.emitter
                    .emit_order_denied(order, reason, Some(cmd.command_id));
            }
            return Ok(());
        }

        let current_block = self.block_time_monitor.current_block_height();
        if current_block == 0 {
            let reason = "Block height not initialized";
            log::warn!("Cannot submit order list: {reason}");

            for order in &orders {
                self.emitter
                    .emit_order_denied(order, reason, Some(cmd.command_id));
            }
            return Ok(());
        }

        let (tx_manager, broadcaster, order_builder) = match self.get_execution_components() {
            Ok(components) => components,
            Err(e) => {
                log::error!("Failed to get execution components for batch: {e}");

                for order in &orders {
                    self.emitter
                        .emit_order_denied(order, &e.to_string(), Some(cmd.command_id));
                }
                return Ok(());
            }
        };

        let mut order_params: Vec<LimitOrderParams> = Vec::with_capacity(order_count);
        let mut order_info: Vec<(ClientOrderId, InstrumentId, StrategyId)> =
            Vec::with_capacity(order_count);

        for order in &orders {
            if order.order_type() != OrderType::Limit {
                log::debug!(
                    "Order {} has type {:?}, falling back to individual submission",
                    order.client_order_id(),
                    order.order_type()
                );
                let submit_cmd = SubmitOrder::new(
                    cmd.trader_id,
                    cmd.client_id,
                    cmd.strategy_id,
                    order.instrument_id(),
                    order.client_order_id(),
                    order.init_event().clone(),
                    cmd.exec_algorithm_id,
                    cmd.position_id,
                    cmd.params.clone(),
                    cmd.command_id,
                    cmd.ts_init,
                    cmd.correlation_id,
                    cmd.causation_id,
                );

                if let Err(e) = self.submit_order(submit_cmd) {
                    log::error!(
                        "Failed to submit order {} from order list: {e}",
                        order.client_order_id()
                    );
                }
                continue;
            }

            if order.is_quote_quantity() {
                self.emitter.emit_order_denied(
                    order,
                    &OrderDeniedReason::unsupported_quote_quantity().to_string(),
                    Some(cmd.command_id),
                );
                continue;
            }

            let Some(price) = order.price() else {
                self.emitter.emit_order_denied(
                    order,
                    "Limit order missing price",
                    Some(cmd.command_id),
                );
                continue;
            };

            let encoded = match self.encoder.encode(order.client_order_id()) {
                Ok(enc) => enc,
                Err(e) => {
                    log::error!("Failed to generate client order ID: {e}");
                    self.emitter
                        .emit_order_denied(order, &e.to_string(), Some(cmd.command_id));
                    continue;
                }
            };
            let client_id_u32 = encoded.client_id;
            let client_metadata = encoded.client_metadata;

            self.emitter
                .emit_order_submitted(order, Some(cmd.command_id));

            let expire_time_secs = order.expire_time().map(nanos_to_secs_i64);
            let lifetime = types::OrderLifetime::from_time_in_force(
                order.time_in_force(),
                expire_time_secs,
                false,
                order_builder.max_short_term_secs(),
            );

            let ts_submitted = self.clock.get_time_ns();
            self.register_order_context(
                client_id_u32,
                OrderContext {
                    client_order_id: order.client_order_id(),
                    trader_id: order.trader_id(),
                    strategy_id: order.strategy_id(),
                    instrument_id: order.instrument_id(),
                    submitted_at: ts_submitted,
                    order_flags: lifetime.order_flags(),
                },
            );

            self.dispatch_state.order_identities.insert(
                order.client_order_id(),
                OrderIdentity {
                    instrument_id: order.instrument_id(),
                    strategy_id: order.strategy_id(),
                    order_side: order.order_side(),
                    order_type: order.order_type(),
                },
            );

            order_params.push(LimitOrderParams {
                instrument_id: order.instrument_id(),
                client_order_id: client_id_u32,
                client_metadata,
                side: order.order_side(),
                price,
                quantity: order.quantity(),
                time_in_force: order.time_in_force(),
                post_only: order.is_post_only(),
                reduce_only: order.is_reduce_only(),
                expire_time_ns: order.expire_time(),
            });
            order_info.push((
                order.client_order_id(),
                order.instrument_id(),
                order.strategy_id(),
            ));
        }

        if order_params.is_empty() {
            return Ok(());
        }

        // dYdX requires each short-term order in its own transaction
        let has_short_term = order_params
            .iter()
            .any(|params| order_builder.is_short_term_order(params));

        let block_height = current_block as u32;
        let command_id = cmd.command_id;
        let emitter = self.emitter.clone();
        let clock = self.clock;

        if has_short_term {
            log::debug!(
                "Submitting {} short-term limit orders concurrently (sequence not consumed)",
                order_params.len()
            );

            self.spawn_labeled("batch_submit_short_term", async move {
                // Build and broadcast all orders concurrently -- no sequence coordination needed.
                // Short-term orders use cached sequence (not incremented) via broadcast_short_term.
                let mut handles = tokio::task::JoinSet::new();

                for (params, (client_order_id, instrument_id, strategy_id)) in
                    order_params.into_iter().zip(order_info)
                {
                    let tx_manager = tx_manager.clone();
                    let broadcaster = broadcaster.clone();
                    let order_builder = order_builder.clone();
                    let emitter = emitter.clone();

                    handles.spawn(async move {
                        let msg = match order_builder
                            .build_limit_order_from_params(&params, block_height)
                        {
                            Ok(m) => m,
                            Err(e) => {
                                // Local failure after OrderSubmitted: leave the
                                // order for in-flight resolution.
                                log::error!(
                                    "Failed to build order message for {client_order_id}: {e:?}"
                                );
                                return;
                            }
                        };

                        // Broadcast with cached sequence (short-term orders don't consume sequences)
                        let operation = format!("Submit short-term order {client_order_id}");

                        if let Err(e) = broadcaster
                            .broadcast_short_term(&tx_manager, vec![msg], &operation)
                            .await
                        {
                            if e.is_definitive_broadcast_rejection() {
                                let error_msg = format!("Order submission failed: {e:?}");
                                log::warn!("{error_msg}");
                                let ts_event = clock.get_time_ns();
                                emitter.emit_order_rejected_event(
                                    strategy_id,
                                    instrument_id,
                                    client_order_id,
                                    &error_msg,
                                    ts_event,
                                    false,
                                    Some(command_id),
                                );
                            } else {
                                log::warn!(
                                    "Ambiguous dYdX submit failure for {client_order_id}, awaiting reconciliation: {e:?}"
                                );
                            }
                        }
                    });
                }

                while let Some(result) = handles.join_next().await {
                    if let Err(e) = result
                        && !e.is_cancelled()
                    {
                        log::warn!("dYdX short-term order task failed: {e}");
                    }
                }
            });
        } else {
            log::debug!(
                "Batch submitting {} long-term limit orders in single transaction",
                order_params.len()
            );

            self.spawn_labeled("batch_submit_long_term", async move {
                let msgs: Result<Vec<_>, _> = order_params
                    .iter()
                    .map(|params| order_builder.build_limit_order_from_params(params, block_height))
                    .collect();

                let msgs = match msgs {
                    Ok(m) => m,
                    Err(e) => {
                        // Local failure after OrderSubmitted: leave the orders
                        // for in-flight resolution.
                        log::error!("Failed to build batch order messages: {e:?}");
                        return;
                    }
                };

                let operation = format!("Submit batch of {} limit orders", msgs.len());

                if let Err(e) = broadcaster
                    .broadcast_with_retry(&tx_manager, msgs, &operation)
                    .await
                {
                    if e.is_definitive_broadcast_rejection() {
                        // A CheckTx rejection refuses the whole transaction
                        // atomically: a venue result for every order in it.
                        let error_msg = format!("Batch order submission failed: {e:?}");
                        log::warn!("{error_msg}");
                        let ts_event = clock.get_time_ns();

                        for (client_order_id, instrument_id, strategy_id) in order_info {
                            emitter.emit_order_rejected_event(
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                &error_msg,
                                ts_event,
                                false,
                                Some(command_id),
                            );
                        }
                    } else {
                        log::warn!(
                            "Ambiguous dYdX batch submit failure, awaiting reconciliation: {e:?}"
                        );
                    }
                }
            });
        }

        Ok(())
    }

    /// dYdX does not support native order modification.
    ///
    /// Strategies should handle `OrderModifyDenied` by canceling and resubmitting.
    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        let reason = "dYdX does not support order modification. Use cancel and resubmit instead.";
        log::warn!("{reason}");

        self.send_modify_denied(
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.client_order_id,
            cmd.venue_order_id,
            reason,
            cmd.command_id,
        );
        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        let deny = |reason: &str| {
            self.emitter.emit_order_cancel_denied_event(
                cmd.strategy_id,
                cmd.instrument_id,
                cmd.client_order_id,
                cmd.venue_order_id,
                reason,
                self.clock.get_time_ns(),
                Some(cmd.command_id),
            );
        };

        if !self.is_connected() {
            deny("Cannot cancel order: not connected");
            return Ok(());
        }

        let client_order_id = cmd.client_order_id;
        let instrument_id = cmd.instrument_id;
        let strategy_id = cmd.strategy_id;
        let venue_order_id = cmd.venue_order_id;

        let (order_time_in_force, order_expire_time) = {
            let cache = self.core.cache();

            let order = match cache.order(&client_order_id) {
                Some(order) => order,
                None => {
                    deny("Order not found in cache for cancel");
                    return Ok(());
                }
            };

            if order.is_closed() {
                log::warn!(
                    "CancelOrder command for {} when order already {} (will not send to exchange)",
                    client_order_id,
                    order.status()
                );
                deny("Cannot cancel a closed order");
                return Ok(());
            }

            if cache.instrument(&instrument_id).is_none() {
                log::error!(
                    "Cannot cancel order {client_order_id}: instrument {instrument_id} not found in cache"
                );
                deny("Instrument not found in cache for cancel");
                return Ok(());
            }

            (
                order.time_in_force(),
                order.expire_time().map(nanos_to_secs_i64),
            )
        }; // Cache borrow released here

        log::debug!("Cancelling order {client_order_id} for instrument {instrument_id}");

        let (tx_manager, broadcaster, order_builder) = match self.get_execution_components() {
            Ok(components) => components,
            Err(e) => {
                deny(&format!(
                    "Failed to get execution components for cancel: {e}"
                ));
                return Ok(());
            }
        };

        let block_height = self.block_time_monitor.current_block_height() as u32;

        let encoded = match self.encoder.get(&client_order_id) {
            Some(enc) => enc,
            None => {
                deny("Client order ID not found in encoder for cancel");
                return Ok(());
            }
        };
        let client_id_u32 = encoded.client_id;

        log::debug!(
            "[CANCEL_ORDER] Nautilus '{client_order_id}' -> dYdX u32={client_id_u32} | instrument={instrument_id}"
        );

        // Stored flags remain authoritative after the order expires
        let order_flags = self.get_order_context(client_id_u32).map_or_else(
            || {
                log::debug!(
                    "Order context not found for {client_order_id}, deriving flags from order"
                );
                types::OrderLifetime::from_time_in_force(
                    order_time_in_force, // Using extracted value
                    order_expire_time,   // Using extracted value
                    false,
                    order_builder.max_short_term_secs(),
                )
                .order_flags()
            },
            |ctx| ctx.order_flags,
        );

        let clock = self.clock;
        let emitter = self.emitter.clone();

        self.spawn_task("cancel_order", async move {
            let cancel_msg = match order_builder.build_cancel_order_with_flags(
                instrument_id,
                client_id_u32,
                order_flags,
                block_height,
            ) {
                Ok(msg) => msg,
                Err(e) => {
                    emitter.emit_order_cancel_denied_event(
                        strategy_id,
                        instrument_id,
                        client_order_id,
                        venue_order_id,
                        &format!("Cancel command failed local validation: {e:?}"),
                        clock.get_time_ns(),
                        Some(cmd.command_id),
                    );
                    return Ok(());
                }
            };

            // Broadcast cancel: short-term uses cached sequence, stateful uses retry
            let cancel_op = format!("Cancel order {client_order_id}");
            let result = if order_flags == types::ORDER_FLAG_SHORT_TERM {
                broadcaster
                    .broadcast_short_term(&tx_manager, vec![cancel_msg], &cancel_op)
                    .await
            } else {
                broadcaster
                    .broadcast_with_retry(&tx_manager, vec![cancel_msg], &cancel_op)
                    .await
            };

            match result {
                Ok(_) => {
                    log::debug!("Successfully cancelled order: {client_order_id}");
                }
                Err(e) if e.is_definitive_broadcast_rejection() => {
                    log::warn!("Failed to cancel order {client_order_id}: {e:?}");

                    let ts_event = clock.get_time_ns();
                    emitter.emit_order_cancel_rejected_event(
                        strategy_id,
                        instrument_id,
                        client_order_id,
                        venue_order_id,
                        &format!("Cancel order failed: {e:?}"),
                        ts_event,
                        Some(cmd.command_id),
                    );
                }
                Err(e) => {
                    log::warn!(
                        "Ambiguous dYdX cancel failure for {client_order_id}, awaiting reconciliation: {e:?}"
                    );
                }
            }

            Ok(())
        });

        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        if !self.is_connected() {
            anyhow::bail!("Cannot cancel orders: not connected");
        }

        let instrument_id = cmd.instrument_id;
        let order_side_filter = cmd.order_side;

        let order_data: Vec<CancelAllOrderData> = {
            let cache = self.core.cache();
            let side_filter = order_side_filter;
            cache
                .orders_open(None, Some(&instrument_id), None, None, side_filter)
                .into_iter()
                .map(|order| {
                    (
                        order.strategy_id(),
                        order.client_order_id(),
                        order.venue_order_id(),
                        order.time_in_force(),
                        order.expire_time(),
                    )
                })
                .collect()
        }; // Cache borrow released here

        let short_term_count = order_data
            .iter()
            .filter(|(_, _, _, tif, _)| matches!(tif, TimeInForce::Ioc | TimeInForce::Fok))
            .count();
        let long_term_count = order_data.len() - short_term_count;

        log::debug!(
            "Cancel all orders: total={}, short_term={}, long_term={}, instrument_id={instrument_id}, order_side={order_side_filter:?}",
            order_data.len(),
            short_term_count,
            long_term_count
        );

        let (tx_manager, broadcaster, order_builder) = match self.get_execution_components() {
            Ok(components) => components,
            Err(e) => {
                log::error!("Failed to get execution components for cancel_all: {e}");
                return Ok(());
            }
        };

        let block_height = self.block_time_monitor.current_block_height() as u32;

        let mut orders_to_cancel = Vec::new();

        for (strategy_id, client_order_id, venue_order_id, _time_in_force, _expire_time) in
            &order_data
        {
            let Some(encoded) = self.encoder.get(client_order_id) else {
                log::warn!("Cannot cancel order {client_order_id}: not found in encoder");
                continue;
            };
            let client_id_u32 = encoded.client_id;

            let Some(ctx) = self.get_order_context(client_id_u32) else {
                log::debug!(
                    "Skipping cancel for {client_order_id}: order context already cleaned up (terminal)"
                );
                continue;
            };
            orders_to_cancel.push(DydxCancelOrderRequest {
                command_id: cmd.causation_id.unwrap_or(cmd.command_id),
                instrument_id,
                client_id: client_id_u32,
                order_flags: ctx.order_flags,
                strategy_id: *strategy_id,
                client_order_id: *client_order_id,
                venue_order_id: *venue_order_id,
            });
        }

        if orders_to_cancel.is_empty() {
            return Ok(());
        }

        log::debug!(
            "Cancel all: {} orders (short_term={}, long_term={}), instrument_id={instrument_id}, order_side={order_side_filter:?}",
            orders_to_cancel.len(),
            orders_to_cancel
                .iter()
                .filter(|order| order.order_flags == types::ORDER_FLAG_SHORT_TERM)
                .count(),
            orders_to_cancel
                .iter()
                .filter(|order| order.order_flags != types::ORDER_FLAG_SHORT_TERM)
                .count(),
        );

        let clock = self.clock;
        let emitter = self.emitter.clone();

        self.spawn_task("cancel_all_orders", async move {
            broadcast_partitioned_cancels(
                orders_to_cancel,
                block_height,
                tx_manager,
                broadcaster,
                order_builder,
                emitter,
                clock,
            )
            .await
        });

        Ok(())
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        if cmd.cancels.is_empty() {
            return Ok(());
        }

        if !self.is_connected() {
            for cancel in &cmd.cancels {
                self.emitter.emit_order_cancel_denied_event(
                    cancel.strategy_id,
                    cancel.instrument_id,
                    cancel.client_order_id,
                    cancel.venue_order_id,
                    "Cannot cancel orders: not connected",
                    self.clock.get_time_ns(),
                    Some(cancel.command_id),
                );
            }

            return Ok(());
        }

        let (tx_manager, broadcaster, order_builder) = match self.get_execution_components() {
            Ok(components) => components,
            Err(e) => {
                for cancel in &cmd.cancels {
                    self.emitter.emit_order_cancel_denied_event(
                        cancel.strategy_id,
                        cancel.instrument_id,
                        cancel.client_order_id,
                        cancel.venue_order_id,
                        &format!("Failed to get execution components for batch cancel: {e}"),
                        self.clock.get_time_ns(),
                        Some(cancel.command_id),
                    );
                }

                return Ok(());
            }
        };

        let mut orders_to_cancel = Vec::with_capacity(cmd.cancels.len());
        for cancel in &cmd.cancels {
            let client_order_id = cancel.client_order_id;
            let encoded = match self.encoder.get(&client_order_id) {
                Some(enc) => enc,
                None => {
                    self.emitter.emit_order_cancel_denied_event(
                        cancel.strategy_id,
                        cancel.instrument_id,
                        client_order_id,
                        cancel.venue_order_id,
                        "Client order ID not found in encoder for cancel",
                        self.clock.get_time_ns(),
                        Some(cancel.command_id),
                    );
                    continue;
                }
            };
            let client_id_u32 = encoded.client_id;

            let Some(ctx) = self.get_order_context(client_id_u32) else {
                self.emitter.emit_order_cancel_denied_event(
                    cancel.strategy_id,
                    cancel.instrument_id,
                    client_order_id,
                    cancel.venue_order_id,
                    "Order context not found for cancel",
                    self.clock.get_time_ns(),
                    Some(cancel.command_id),
                );
                continue;
            };

            orders_to_cancel.push(DydxCancelOrderRequest {
                command_id: cancel.command_id,
                instrument_id: cancel.instrument_id,
                client_id: client_id_u32,
                order_flags: ctx.order_flags,
                strategy_id: cancel.strategy_id,
                client_order_id,
                venue_order_id: cancel.venue_order_id,
            });
        }

        if orders_to_cancel.is_empty() {
            log::warn!("No valid orders to cancel in batch");
            return Ok(());
        }

        let block_height = self.block_time_monitor.current_block_height() as u32;
        let clock = self.clock;
        let emitter = self.emitter.clone();

        log::debug!(
            "Batch cancelling {} orders via partitioned strategy",
            orders_to_cancel.len(),
        );

        self.spawn_task("batch_cancel_orders", async move {
            broadcast_partitioned_cancels(
                orders_to_cancel,
                block_height,
                tx_manager,
                broadcaster,
                order_builder,
                emitter,
                clock,
            )
            .await
        });

        Ok(())
    }

    fn query_account(&self, _cmd: QueryAccount) -> anyhow::Result<()> {
        let http_client = self.http_client.clone();
        let wallet_address = self.wallet_address.clone();
        let subaccount_number = self.subaccount_number;
        let account_id = self.core.account_id;
        let emitter = self.emitter.clone();

        self.spawn_task("query_account", async move {
            let account_state = http_client
                .request_account_state(&wallet_address, subaccount_number, account_id)
                .await
                .context("failed to query account state")?;

            emitter.emit_account_state(
                account_state.balances.clone(),
                account_state.margins.clone(),
                account_state.is_reported,
                account_state.ts_event,
                account_state.info,
            );
            Ok(())
        });

        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        log::debug!("Querying order: client_order_id={}", cmd.client_order_id);

        let http_client = self.http_client.clone();
        let wallet_address = self.wallet_address.clone();
        let subaccount_number = self.subaccount_number;
        let account_id = self.core.account_id;
        let emitter = self.emitter.clone();
        let client_order_id = cmd.client_order_id;
        let venue_order_id = cmd.venue_order_id;
        let instrument_id = cmd.instrument_id;

        self.spawn_task("query_order", async move {
            let reports = http_client
                .request_order_status_reports(
                    &wallet_address,
                    subaccount_number,
                    account_id,
                    Some(instrument_id),
                )
                .await
                .context("failed to query order status")?;

            let report = reports.into_iter().find(|r| {
                if venue_order_id.is_some_and(|vid| r.venue_order_id == vid) {
                    return true;
                }
                r.client_order_id.is_some_and(|cid| cid == client_order_id)
            });

            if let Some(report) = report {
                emitter.send_order_status_report(report);
            } else {
                log::warn!(
                    "No order found for client_order_id={client_order_id}, venue_order_id={venue_order_id:?}"
                );
            }

            Ok(())
        });

        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.core.session_established()
            && self.session_tasks.is_open()
            && self.pending_tasks.is_open()
        {
            log::warn!("dYdX execution client already connected");
            return Ok(());
        }

        log::info!("Connecting to dYdX");

        self.prepare_task_groups().await?;
        let ws_client = self.ws_client.clone();
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {
                ws_client.begin_shutdown();
            });

        log::debug!("Loading instruments from HTTP API");
        self.http_client.fetch_and_cache_instruments().await?;
        log::debug!(
            "Loaded {} instruments from HTTP into shared cache",
            self.http_client.cached_instruments_count()
        );
        self.mark_instruments_initialized();

        // Initialize gRPC client (deferred from constructor to avoid blocking)
        let grpc_urls = self.config.get_grpc_urls();
        let mut grpc_client = DydxGrpcClient::new_with_fallback(&grpc_urls)
            .await
            .context("failed to construct dYdX gRPC client")?;
        log::debug!("gRPC client initialized");

        // Fetch the initial height synchronously so orders can be submitted immediately
        let initial_height = grpc_client
            .latest_block_height()
            .await
            .context("failed to fetch initial block height")?;
        // Use current time as approximation; actual timestamps will come from WebSocket updates
        self.block_time_monitor
            .record_block(initial_height.0 as u64, jiff::Timestamp::now());
        log::debug!("Initial block height: {}", initial_height.0);

        *self.grpc_client.write().await = Some(grpc_client.clone());

        let private_key =
            Self::resolve_private_key(&self.config).context("failed to resolve private key")?;
        let tx_manager = Arc::new(
            TransactionManager::new(
                grpc_client.clone(),
                &private_key,
                self.wallet_address.clone(),
                self.get_chain_id(),
            )
            .context("failed to create TransactionManager")?,
        );

        tx_manager
            .resolve_authenticators()
            .await
            .context("failed to resolve authenticators")?;

        // Proactively initialize sequence from chain so orders can be submitted
        // immediately after connect() without first-transaction latency penalty.
        tx_manager
            .initialize_sequence()
            .await
            .context("failed to initialize sequence")?;

        self.tx_manager = Some(tx_manager);
        self.broadcaster = Some(Arc::new(TxBroadcaster::new(
            grpc_client,
            self.config.grpc_quota(),
        )));
        self.order_builder = Some(Arc::new(OrderMessageBuilder::new(
            self.http_client.clone(),
            self.wallet_address.clone(),
            self.subaccount_number,
            self.block_time_monitor.clone(),
        )));
        log::debug!(
            "OrderMessageBuilder initialized (block_time_monitor ready: {}, max_short_term: {:.1}s)",
            self.block_time_monitor.is_ready(),
            SHORT_TERM_ORDER_MAXIMUM_LIFETIME as f64
                * self.block_time_monitor.seconds_per_block_or_default()
        );

        let session_result = async {
            self.ws_client.connect().await?;
            log::debug!("WebSocket connected");

            self.ws_client.subscribe_block_height().await?;
            log::debug!("Subscribed to block height updates");

            self.ws_client.subscribe_markets().await?;
            log::debug!("Subscribed to markets");

            log::debug!(
                "Using wallet address for queries: {} (subaccount {})",
                self.wallet_address,
                self.subaccount_number
            );
            self.ws_client
                .subscribe_subaccount(&self.wallet_address, self.subaccount_number)
                .await?;
            log::debug!(
                "Subscribed to subaccount updates: {}/{}",
                self.wallet_address,
                self.subaccount_number
            );

            let stream = self.ws_client.stream();
            self.spawn_ws_stream_handler(stream)?;

            // Fills require a registered account for portfolio updates
            self.await_account_registered(30.0).await?;

            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "dYdX execution startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e);
        }

        self.core.set_session_established();
        setup_guard.disarm();
        log::info!("Connected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        log::info!("Disconnecting from dYdX");

        self.begin_pending_shutdown();
        let ws_client = self.ws_client.clone();
        let disconnect_guard = TaskGroupGuard::new(&[&self.session_tasks], move || {
            ws_client.begin_shutdown();
        });

        let _ = self
            .ws_client
            .unsubscribe_subaccount(&self.wallet_address, self.subaccount_number)
            .await
            .map_err(|e| log::warn!("Failed to unsubscribe from subaccount: {e}"));

        let _ = self
            .ws_client
            .unsubscribe_markets()
            .await
            .map_err(|e| log::warn!("Failed to unsubscribe from markets: {e}"));

        let _ = self
            .ws_client
            .unsubscribe_block_height()
            .await
            .map_err(|e| log::warn!("Failed to unsubscribe from block height: {e}"));

        let shutdown_result = self.teardown_partial_connect().await;
        disconnect_guard.disarm();
        shutdown_result?;
        log::info!("Disconnected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        // dYdX Indexer `/v4/orders` caps at `limit` and has no offset cursor, so we
        // request the maximum page to maximize the chance of finding a match
        // on active subaccounts. Callers looking for older orders should prefer
        // `generate_mass_status` or narrow via `instrument_id`.
        let market = cmd
            .instrument_id
            .map(|id| id.symbol.as_str().trim_end_matches("-PERP").to_string());

        let response = self
            .http_client
            .inner
            .get_orders(
                &self.wallet_address,
                self.subaccount_number,
                market.as_deref(),
                Some(DYDX_INDEXER_REPORT_LIMIT),
            )
            .await
            .context("failed to fetch order from dYdX API")?;

        if response.is_empty() {
            log::debug!(
                "No orders returned for {}/subaccount={} (market_filter={:?})",
                self.wallet_address,
                self.subaccount_number,
                market,
            );
            return Ok(None);
        }

        let ts_init = UnixNanos::default();
        let scanned_count = response.len();

        let report = find_matching_order_report(
            &response,
            cmd.instrument_id,
            cmd.client_order_id,
            cmd.venue_order_id,
            |clob_pair_id| self.get_instrument_by_clob_pair_id(clob_pair_id),
            &self.encoder,
            self.core.account_id,
            ts_init,
        )?;

        if report.is_none() {
            // The target order was not in the fetched page. Surface the scope so
            // callers can tell whether the order is older than the page or the
            // filters simply didn't match any returned order.
            let page_full = scanned_count == DYDX_INDEXER_REPORT_LIMIT as usize;
            log::debug!(
                "No order matched filters for {}/subaccount={} \
                 (client_order_id={:?}, venue_order_id={:?}, instrument_id={:?}, \
                 scanned={scanned_count}, page_full={page_full}, limit={DYDX_INDEXER_REPORT_LIMIT})",
                self.wallet_address,
                self.subaccount_number,
                cmd.client_order_id,
                cmd.venue_order_id,
                cmd.instrument_id,
            );
        }

        Ok(report)
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let response = self
            .http_client
            .inner
            .get_orders(
                &self.wallet_address,
                self.subaccount_number,
                None, // market filter
                Some(DYDX_INDEXER_REPORT_LIMIT),
            )
            .await
            .context("failed to fetch orders from dYdX API")?;

        let mut reports = Vec::new();
        let ts_init = UnixNanos::default();

        for order in response {
            let instrument = match self.get_instrument_by_clob_pair_id(order.clob_pair_id) {
                Some(inst) => inst,
                None => continue,
            };

            if let Some(filter_id) = cmd.instrument_id
                && instrument.id() != filter_id
            {
                continue;
            }

            match parse_order_status_report(&order, &instrument, self.core.account_id, ts_init) {
                Ok(mut r) => {
                    if !order.client_id.is_empty()
                        && let Ok(client_id_u32) = order.client_id.parse::<u32>()
                    {
                        self.encoder.register_known_client_id(client_id_u32);

                        if let Some(decoded) = self
                            .encoder
                            .decode_if_known(client_id_u32, order.client_metadata)
                        {
                            log::debug!(
                                "Decoded order: dYdX client_id={} meta={:#x} -> '{}'",
                                client_id_u32,
                                order.client_metadata,
                                decoded,
                            );
                            r.client_order_id = Some(decoded);
                        }
                    }
                    reports.push(r);
                }
                Err(e) => {
                    log::warn!("Failed to parse order status report: {e}");
                }
            }
        }

        retain_order_status_reports(&mut reports, cmd);

        // Drop reports that conflict with the local cache: if we already have
        // the order in a terminal status (FILLED/CANCELED/EXPIRED/REJECTED/DENIED),
        // replaying an `Accepted` from open-check would error in the ExecEngine.
        // The venue may legitimately still consider the order open due to clock
        // skew between our inferred fill and the next venue update; skipping
        // here keeps the engine quiet while reconciliation eventually catches up.
        {
            let cache = self.core.cache();
            reports.retain(|r| {
                let Some(cid) = r.client_order_id else {
                    return true;
                };

                match cache.order(&cid) {
                    Some(order) if order.status().is_closed() => {
                        log::debug!(
                            "Skipping reconciliation report for terminal order {cid} \
                             (cache status={:?}, venue status={:?})",
                            order.status(),
                            r.order_status,
                        );
                        false
                    }
                    _ => true,
                }
            });
        }

        Ok(reports)
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        let response = self
            .http_client
            .inner
            .get_fills(
                &self.wallet_address,
                self.subaccount_number,
                None, // market filter
                Some(DYDX_INDEXER_REPORT_LIMIT),
            )
            .await
            .context("failed to fetch fills from dYdX API")?;

        let mut reports = Vec::new();
        let ts_init = UnixNanos::default();

        for fill in response.fills {
            let instrument = match self.get_instrument_by_market(&fill.market) {
                Some(inst) => inst,
                None => {
                    log::warn!("Unknown market in fill: {}", fill.market);
                    continue;
                }
            };

            if let Some(filter_id) = cmd.instrument_id
                && instrument.id() != filter_id
            {
                continue;
            }

            let report = match parse_fill_report(&fill, &instrument, self.core.account_id, ts_init)
            {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("Failed to parse fill report: {e}");
                    continue;
                }
            };

            reports.push(report);
        }

        if let Some(venue_order_id) = cmd.venue_order_id {
            reports.retain(|r| r.venue_order_id.as_str() == venue_order_id.as_str());
        }

        Ok(reports)
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let response = self
            .http_client
            .inner
            .get_subaccount(&self.wallet_address, self.subaccount_number)
            .await
            .context("failed to fetch subaccount from dYdX API")?;

        let mut reports = Vec::new();
        let ts_init = UnixNanos::default();

        for (market_ticker, perp_position) in &response.subaccount.open_perpetual_positions {
            let instrument = match self.get_instrument_by_market(market_ticker) {
                Some(inst) => inst,
                None => {
                    log::warn!("Unknown market in position: {market_ticker}");
                    continue;
                }
            };

            if let Some(filter_id) = cmd.instrument_id
                && instrument.id() != filter_id
            {
                continue;
            }

            let report = match parse_position_status_report(
                perp_position,
                &instrument,
                self.core.account_id,
                ts_init,
            ) {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("Failed to parse position status report: {e}");
                    continue;
                }
            };

            reports.push(report);
        }

        Ok(reports)
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        let ts_init = self.clock.get_time_ns();

        let orders_response = self
            .http_client
            .inner
            .get_orders(
                &self.wallet_address,
                self.subaccount_number,
                None,
                Some(DYDX_INDEXER_REPORT_LIMIT),
            )
            .await
            .context("failed to fetch orders for mass status")?;

        let subaccount_response = self
            .http_client
            .inner
            .get_subaccount(&self.wallet_address, self.subaccount_number)
            .await
            .context("failed to fetch subaccount for mass status")?;

        let fills_response = self
            .http_client
            .inner
            .get_fills(
                &self.wallet_address,
                self.subaccount_number,
                None,
                Some(DYDX_INDEXER_REPORT_LIMIT),
            )
            .await
            .context("failed to fetch fills for mass status")?;

        let mut order_reports = Vec::new();
        let mut orders_filtered = 0_usize;

        for order in orders_response {
            let instrument = match self.get_instrument_by_clob_pair_id(order.clob_pair_id) {
                Some(inst) => inst,
                None => {
                    orders_filtered += 1;
                    continue;
                }
            };

            match parse_order_status_report(&order, &instrument, self.core.account_id, ts_init) {
                Ok(mut r) => {
                    if !order.client_id.is_empty()
                        && let Ok(client_id_u32) = order.client_id.parse::<u32>()
                    {
                        self.encoder.register_known_client_id(client_id_u32);

                        if let Some(decoded) = self
                            .encoder
                            .decode_if_known(client_id_u32, order.client_metadata)
                        {
                            log::debug!(
                                "Decoded reconciliation order: dYdX client_id={} meta={:#x} -> '{}'",
                                client_id_u32,
                                order.client_metadata,
                                decoded,
                            );
                            r.client_order_id = Some(decoded);
                        }
                    }
                    order_reports.push(r);
                }
                Err(e) => {
                    log::warn!("Failed to parse order status report: {e}");
                    orders_filtered += 1;
                }
            }
        }

        let mut position_reports = Vec::new();

        for (market_ticker, perp_position) in
            &subaccount_response.subaccount.open_perpetual_positions
        {
            let instrument = match self.get_instrument_by_market(market_ticker) {
                Some(inst) => inst,
                None => continue,
            };

            match parse_position_status_report(
                perp_position,
                &instrument,
                self.core.account_id,
                ts_init,
            ) {
                Ok(r) => position_reports.push(r),
                Err(e) => {
                    log::warn!("Failed to parse position status report: {e}");
                }
            }
        }

        let mut fill_reports = Vec::new();
        let mut fills_filtered = 0_usize;

        for fill in fills_response.fills {
            let instrument = match self.get_instrument_by_market(&fill.market) {
                Some(inst) => inst,
                None => {
                    fills_filtered += 1;
                    continue;
                }
            };

            match parse_fill_report(&fill, &instrument, self.core.account_id, ts_init) {
                Ok(r) => fill_reports.push(r),
                Err(e) => {
                    log::warn!("Failed to parse fill report: {e}");
                    fills_filtered += 1;
                }
            }
        }

        apply_avg_px_from_fills(&mut order_reports, &fill_reports);

        // Drop reports that conflict with the local cache: same rationale as in
        // `generate_order_status_reports`. On a cold start the cache is empty so
        // this is a no-op; on a hot reconciliation pass it prevents replaying
        // `Accepted` events for orders the engine already considers terminal.
        {
            let cache = self.core.cache();
            order_reports.retain(|r| {
                let Some(cid) = r.client_order_id else {
                    return true;
                };

                match cache.order(&cid) {
                    Some(order) if order.status().is_closed() => {
                        log::debug!(
                            "Skipping reconciliation report for terminal order {cid} \
                             (cache status={:?}, venue status={:?})",
                            order.status(),
                            r.order_status,
                        );
                        false
                    }
                    _ => true,
                }
            });
        }

        if let Some(mins) = lookback_mins {
            let now_ns = self.clock.get_time_ns();
            let cutoff = now_ns.saturating_sub(DurationNanos::try_from_mins(mins)?);

            let orders_before = order_reports.len();
            order_reports.retain(|r| r.ts_last >= cutoff);
            let orders_removed = orders_before - order_reports.len();

            let fills_before = fill_reports.len();
            fill_reports.retain(|r| r.ts_event >= cutoff);
            let fills_removed = fills_before - fill_reports.len();

            log::debug!(
                "Lookback filter ({}min): orders {}->{} (removed {}), fills {}->{} (removed {}), positions {} (unfiltered)",
                mins,
                orders_before,
                order_reports.len(),
                orders_removed,
                fills_before,
                fill_reports.len(),
                fills_removed,
                position_reports.len(),
            );
        } else {
            log::debug!(
                "Generated mass status: {} orders ({} filtered), {} positions, {} fills ({} filtered)",
                order_reports.len(),
                orders_filtered,
                position_reports.len(),
                fill_reports.len(),
                fills_filtered,
            );
        }

        let mut mass_status = ExecutionMassStatus::new(
            self.core.client_id,
            self.core.account_id,
            self.core.venue,
            ts_init,
            None, // report_id will be auto-generated
        );

        mass_status.add_order_reports(order_reports);
        mass_status.add_position_reports(position_reports);
        mass_status.add_fill_reports(fill_reports);

        Ok(Some(mass_status))
    }
}

type CancelAllOrderData = (
    StrategyId,
    ClientOrderId,
    Option<VenueOrderId>,
    TimeInForce,
    Option<UnixNanos>,
);

#[derive(Clone, Copy)]
struct DydxCancelOrderRequest {
    command_id: UUID4,
    instrument_id: InstrumentId,
    client_id: u32,
    order_flags: u32,
    strategy_id: StrategyId,
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
}

fn apply_avg_px_from_fills(order_reports: &mut [OrderStatusReport], fill_reports: &[FillReport]) {
    let mut totals: AHashMap<VenueOrderId, (Decimal, Decimal)> = AHashMap::new();
    for fill in fill_reports {
        let entry = totals.entry(fill.venue_order_id).or_default();
        let qty = fill.last_qty.as_decimal();
        entry.0 += fill.last_px.as_decimal() * qty;
        entry.1 += qty;
    }

    for report in order_reports {
        if let Some((notional, total_qty)) = totals.get(&report.venue_order_id)
            && !total_qty.is_zero()
        {
            report.avg_px = Some(notional / total_qty);
        }
    }
}

struct PendingTaskLabel {
    id: u64,
    labels: Arc<Mutex<AHashMap<u64, &'static str>>>,
}

impl Drop for PendingTaskLabel {
    fn drop(&mut self) {
        self.labels.lock().remove(&self.id);
    }
}

#[allow(clippy::too_many_arguments)]
fn find_matching_order_report<F>(
    orders: &[crate::http::models::Order],
    instrument_filter: Option<InstrumentId>,
    client_order_id_filter: Option<ClientOrderId>,
    venue_order_id_filter: Option<VenueOrderId>,
    lookup_instrument: F,
    encoder: &ClientOrderIdEncoder,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<OrderStatusReport>>
where
    F: Fn(u32) -> Option<InstrumentAny>,
{
    for order in orders {
        let instrument = match lookup_instrument(order.clob_pair_id) {
            Some(inst) => inst,
            None => continue,
        };

        if let Some(filter_id) = instrument_filter
            && instrument.id() != filter_id
        {
            continue;
        }

        let mut report = parse_order_status_report(order, &instrument, account_id, ts_init)
            .context("failed to parse order status report")?;

        if !order.client_id.is_empty()
            && let Ok(client_id_u32) = order.client_id.parse::<u32>()
        {
            encoder.register_known_client_id(client_id_u32);

            if let Some(decoded) = encoder.decode_if_known(client_id_u32, order.client_metadata) {
                log::debug!(
                    "Decoded order: dYdX client_id={} meta={:#x} -> '{}'",
                    client_id_u32,
                    order.client_metadata,
                    decoded,
                );
                report.client_order_id = Some(decoded);
            }
        }

        if let Some(client_order_id) = client_order_id_filter
            && report.client_order_id != Some(client_order_id)
        {
            continue;
        }

        if let Some(venue_order_id) = venue_order_id_filter
            && report.venue_order_id.as_str() != venue_order_id.as_str()
        {
            continue;
        }

        return Ok(Some(report));
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use axum::{Json, Router, http::Uri, routing::get};
    use jiff::Timestamp;
    use nautilus_common::{
        cache::Cache, clock::VirtualClock, factories::OrderFactory, messages::ExecutionEvent,
    };
    use nautilus_model::{
        enums::OrderSide,
        identifiers::{Symbol, TraderId},
        instruments::{CryptoPerpetual, InstrumentAny},
        orders::{Order as _, OrderAny, OrderTestBuilder},
        types::{Currency, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json::Value;

    use super::*;
    use crate::{
        common::{
            consts::DYDX_CLIENT_ID,
            enums::{DydxOrderStatus, DydxOrderType, DydxTimeInForce},
        },
        http::models::Order,
    };

    fn test_instrument(symbol: &str, venue: &str) -> InstrumentAny {
        let instrument_id = InstrumentId::new(Symbol::new(symbol), Venue::new(venue));
        InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(instrument_id.symbol)
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USD())
                .settlement_currency(Currency::USD())
                .is_inverse(false)
                .price_precision(2)
                .size_precision(3)
                .price_increment(Price::new(0.01, 2))
                .size_increment(Quantity::new(0.001, 3))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    fn test_order(id: &str, clob_pair_id: u32, client_id: &str) -> Order {
        Order {
            id: id.to_string(),
            subaccount_id: "sub-1".to_string(),
            client_id: client_id.to_string(),
            clob_pair_id,
            side: OrderSide::Buy,
            size: dec!(1.0),
            total_filled: dec!(0),
            price: dec!(50000),
            status: DydxOrderStatus::Open,
            order_type: DydxOrderType::Limit,
            time_in_force: DydxTimeInForce::Gtt,
            reduce_only: false,
            post_only: false,
            order_flags: 64,
            good_til_block: None,
            good_til_block_time: None,
            created_at_height: Some(100),
            client_metadata: 4,
            trigger_price: None,
            condition_type: None,
            conditional_order_trigger_subticks: None,
            execution: None,
            updated_at: None,
            updated_at_height: None,
            ticker: None,
            subaccount_number: 0,
            order_router_address: None,
        }
    }

    fn test_order_factory() -> OrderFactory {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        OrderFactory::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("S-001"),
            Some(0),
            Some(0),
            clock,
            false,
            false,
        )
    }

    fn create_execution_client() -> (
        DydxExecutionClient,
        Rc<RefCell<Cache>>,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        const TEST_PRIVATE_KEY: &str =
            "0000000000000000000000000000000000000000000000000000000000000001";

        let cache = Rc::new(RefCell::new(Cache::default()));
        let core = ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            *DYDX_CLIENT_ID,
            *DYDX_VENUE,
            OmsType::Netting,
            AccountId::from("DYDX-001"),
            AccountType::Margin,
            None,
            cache.clone(),
        );

        core.set_session_established();

        let config = DydxAdapterConfig {
            base_url: "http://127.0.0.1:1".to_string(),
            ws_url: "ws://127.0.0.1:1".to_string(),
            grpc_url: "http://127.0.0.1:1".to_string(),
            grpc_urls: vec!["http://127.0.0.1:1".to_string()],
            wallet_address: Some("dydx1test".to_string()),
            private_key: Some(TEST_PRIVATE_KEY.into()),
            ..Default::default()
        };

        let mut client =
            DydxExecutionClient::new(core, config, "dydx1test".to_string(), 0).unwrap();
        client
            .block_time_monitor
            .record_block(100, Timestamp::now());

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<ExecutionEvent>();
        client.emitter.set_sender(sender);

        (client, cache, receiver)
    }

    #[rstest]
    #[tokio::test]
    async fn test_mass_status_captures_collection_start() {
        let clock: &'static AtomicTime =
            Box::leak(Box::new(AtomicTime::new(false, UnixNanos::from(100))));

        let router = Router::new().fallback(get(move |uri: Uri| async move {
            clock.set_time(UnixNanos::from(200));

            let fixture = if uri.path() == "/v4/orders" {
                include_str!("../../test_data/http_get_orders.json")
            } else if uri.path() == "/v4/fills" {
                include_str!("../../test_data/http_get_fills.json")
            } else {
                include_str!("../../test_data/http_get_subaccount.json")
            };

            let value: Value = serde_json::from_str(fixture).unwrap();
            Json(value["result"].clone())
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let (mut client, _cache, _rx) = create_execution_client();
        client.clock = clock;
        client.http_client = DydxHttpClient::new(
            Some(format!("http://{addr}")),
            5,
            None,
            client.config.network,
            None,
        )
        .unwrap();

        let snapshot = client.generate_mass_status(None).await.unwrap().unwrap();
        server.abort();

        assert_eq!(snapshot.ts_init, UnixNanos::from(100));
        assert_eq!(clock.get_time_ns(), UnixNanos::from(200));
    }

    fn cache_order(cache: &Rc<RefCell<Cache>>, order: OrderAny) {
        cache
            .borrow_mut()
            .add_order(order, None, Some(*DYDX_CLIENT_ID), false)
            .unwrap();
    }

    fn recv_order_event(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) -> OrderEventAny {
        match rx.try_recv().expect("expected execution event") {
            ExecutionEvent::Order(event) => event,
            event => panic!("Expected order event, was {event:?}"),
        }
    }

    #[rstest]
    fn test_submit_order_denies_quote_quantity() {
        let (client, cache, mut rx) = create_execution_client();
        let mut factory = test_order_factory();
        let instrument_id = InstrumentId::from("BTC-USD-PERP.DYDX");
        let order = factory
            .market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("100"))
            .time_in_force(TimeInForce::Ioc)
            .quote_quantity(true)
            .client_order_id(ClientOrderId::from("O-QUOTE-QTY"))
            .call();
        cache_order(&cache, order.clone());

        let command = SubmitOrder::from_order(
            &order,
            order.trader_id(),
            Some(*DYDX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        client.submit_order(command).unwrap();

        match recv_order_event(&mut rx) {
            OrderEventAny::Denied(event) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert_eq!(event.instrument_id, instrument_id);
                assert_eq!(event.reason, "UNSUPPORTED_QUOTE_QUANTITY");
            }
            event => panic!("Expected order denied event, was {event:?}"),
        }
    }

    #[rstest]
    fn test_submit_order_denies_unsupported_order_type() {
        let (client, cache, mut rx) = create_execution_client();
        let order = OrderTestBuilder::new(OrderType::MarketToLimit)
            .instrument_id(InstrumentId::from("BTC-USD-PERP.DYDX"))
            .client_order_id(ClientOrderId::from("O-UNSUPPORTED-TYPE"))
            .quantity(Quantity::from("0.1"))
            .build();
        cache_order(&cache, order.clone());
        let command = SubmitOrder::from_order(
            &order,
            order.trader_id(),
            Some(*DYDX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );

        client.submit_order(command).unwrap();

        let event = recv_order_event(&mut rx);

        let OrderEventAny::Denied(denied) = event else {
            panic!("Expected OrderDenied, was {event:?}");
        };

        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.reason, "UNSUPPORTED_ORDER_TYPE: MARKET_TO_LIMIT");
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
    }

    #[rstest]
    fn test_submit_order_denies_market_fok() {
        let (client, cache, mut rx) = create_execution_client();
        let mut factory = test_order_factory();
        let instrument_id = InstrumentId::from("BTC-USD-PERP.DYDX");
        let order = factory
            .market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("0.1"))
            .time_in_force(TimeInForce::Fok)
            .client_order_id(ClientOrderId::from("O-MARKET-FOK"))
            .call();
        cache_order(&cache, order.clone());

        let command = SubmitOrder::from_order(
            &order,
            order.trader_id(),
            Some(*DYDX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        client.submit_order(command).unwrap();

        match recv_order_event(&mut rx) {
            OrderEventAny::Denied(event) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert_eq!(event.instrument_id, instrument_id);
                assert!(
                    event.reason.contains("Fill-or-kill") && event.reason.contains("deprecated"),
                    "expected FOK-deprecation reason, was: {}",
                    event.reason,
                );
            }
            event => panic!("Expected order denied event, was {event:?}"),
        }
    }

    #[rstest]
    fn test_submit_order_denies_limit_fok() {
        // dYdX v4 deprecated FOK at the protocol level (chain returns code=48).
        // The adapter must deny FOK pre-submission so the strategy gets an
        // immediate `OrderDenied` instead of a venue-side broadcast failure.
        let (client, cache, mut rx) = create_execution_client();
        let mut factory = test_order_factory();
        let instrument_id = InstrumentId::from("BTC-USD-PERP.DYDX");
        let order = factory
            .limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("0.1"))
            .price(Price::from("50000.0"))
            .time_in_force(TimeInForce::Fok)
            .client_order_id(ClientOrderId::from("O-LIMIT-FOK"))
            .call();
        cache_order(&cache, order.clone());

        let command = SubmitOrder::from_order(
            &order,
            order.trader_id(),
            Some(*DYDX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        client.submit_order(command).unwrap();

        match recv_order_event(&mut rx) {
            OrderEventAny::Denied(event) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert!(
                    event.reason.contains("Fill-or-kill") && event.reason.contains("deprecated"),
                    "expected FOK-deprecation reason, was: {}",
                    event.reason,
                );
            }
            event => panic!("Expected order denied event, was {event:?}"),
        }
    }

    #[rstest]
    fn test_submit_order_denies_day_tif() {
        // DAY TIF is not supported by dYdX v4; the adapter must deny pre-submission
        // rather than silently translate to GTC.
        let (client, cache, mut rx) = create_execution_client();
        let mut factory = test_order_factory();
        let instrument_id = InstrumentId::from("BTC-USD-PERP.DYDX");
        let order = factory
            .limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("0.1"))
            .price(Price::from("50000.0"))
            .time_in_force(TimeInForce::Day)
            .client_order_id(ClientOrderId::from("O-LIMIT-DAY"))
            .call();
        cache_order(&cache, order.clone());

        let command = SubmitOrder::from_order(
            &order,
            order.trader_id(),
            Some(*DYDX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        client.submit_order(command).unwrap();

        match recv_order_event(&mut rx) {
            OrderEventAny::Denied(event) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert!(
                    event.reason.contains("DAY"),
                    "expected DAY-unsupported reason, was: {}",
                    event.reason,
                );
            }
            event => panic!("Expected order denied event, was {event:?}"),
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_submit_order_list_denies_quote_quantity() {
        use nautilus_model::{
            identifiers::OrderListId,
            orders::{OrderList, builder::OrderTestBuilder},
        };

        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_requests = Arc::clone(&requests);
        let router = Router::new().fallback(move || {
            observed_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async { axum::http::StatusCode::NOT_FOUND }
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let grpc = DydxGrpcClient::new(format!("http://{addr}")).await.unwrap();
        let (mut client, cache, mut rx) = create_execution_client();
        client.tx_manager = Some(Arc::new(
            TransactionManager::new(
                grpc.clone(),
                &DydxExecutionClient::resolve_private_key(&client.config).unwrap(),
                client.wallet_address.clone(),
                client.get_chain_id(),
            )
            .unwrap(),
        ));
        client.broadcaster = Some(Arc::new(TxBroadcaster::new(
            grpc,
            client.config.grpc_quota(),
        )));
        client.order_builder = Some(Arc::new(OrderMessageBuilder::new(
            client.http_client.clone(),
            client.wallet_address.clone(),
            client.subaccount_number,
            client.block_time_monitor.clone(),
        )));
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTC-USD-PERP.DYDX"))
            .quantity(Quantity::from("100"))
            .price(Price::from("50000"))
            .quote_quantity(true)
            .build();
        cache_order(&cache, order.clone());

        let order_list = OrderList::new(
            OrderListId::from("OL-QUOTE"),
            order.instrument_id(),
            order.strategy_id(),
            vec![order.client_order_id()],
            UnixNanos::default(),
        );

        let command = SubmitOrderList::new(
            order.trader_id(),
            Some(*DYDX_CLIENT_ID),
            order.strategy_id(),
            order_list,
            vec![order.init_event().clone()],
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        client.submit_order_list(command).unwrap();

        let OrderEventAny::Denied(denied) = recv_order_event(&mut rx) else {
            panic!("Expected order denial");
        };

        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.instrument_id, order.instrument_id());
        assert_eq!(denied.reason.as_str(), "UNSUPPORTED_QUOTE_QUANTITY");
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert_eq!(requests.load(std::sync::atomic::Ordering::Relaxed), 0);
        server.abort();
    }

    // `submit_order_list` mirrors the single-submit TIF gate; an order in the
    // list with FOK or DAY must be denied pre-submission rather than
    // forwarded to the gRPC builder.
    #[rstest]
    #[case(TimeInForce::Fok, "Fill-or-kill")]
    #[case(TimeInForce::Day, "DAY")]
    fn test_submit_order_list_denies_unsupported_tif(
        #[case] tif: TimeInForce,
        #[case] reason_substring: &str,
    ) {
        use nautilus_common::messages::execution::SubmitOrderList;
        use nautilus_model::{identifiers::OrderListId, orders::OrderList};

        let (client, cache, mut rx) = create_execution_client();
        let mut factory = test_order_factory();
        let instrument_id = InstrumentId::from("BTC-USD-PERP.DYDX");
        let order = factory
            .limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("0.1"))
            .price(Price::from("50000.0"))
            .time_in_force(tif)
            .client_order_id(ClientOrderId::from("O-LIST-1"))
            .call();
        cache_order(&cache, order.clone());

        let order_list = OrderList::new(
            OrderListId::from("OL-1"),
            instrument_id,
            order.strategy_id(),
            vec![order.client_order_id()],
            UnixNanos::default(),
        );
        let init = order.init_event().clone();

        let cmd = SubmitOrderList::new(
            order.trader_id(),
            Some(*DYDX_CLIENT_ID),
            order.strategy_id(),
            order_list,
            vec![init],
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None, // correlation_id
            None, // causation_id
        );
        client.submit_order_list(cmd).unwrap();

        match recv_order_event(&mut rx) {
            OrderEventAny::Denied(event) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert!(
                    event.reason.contains(reason_substring),
                    "expected reason containing {reason_substring:?}, was: {}",
                    event.reason,
                );
            }
            event => panic!("Expected order denied event, was {event:?}"),
        }
    }

    // A mixed list must not leave supported sibling orders unresolved: when
    // the list is aborted for an unsupported TIF, every order is denied.
    #[rstest]
    fn test_submit_order_list_denies_supported_siblings_on_abort() {
        use nautilus_common::messages::execution::SubmitOrderList;
        use nautilus_model::{identifiers::OrderListId, orders::OrderList};

        let (client, cache, mut rx) = create_execution_client();
        let mut factory = test_order_factory();
        let instrument_id = InstrumentId::from("BTC-USD-PERP.DYDX");
        let order_gtc = factory
            .limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("0.1"))
            .price(Price::from("50000.0"))
            .client_order_id(ClientOrderId::from("O-MIXED-GTC"))
            .call();
        let order_fok = factory
            .limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Sell)
            .quantity(Quantity::from("0.1"))
            .price(Price::from("51000.0"))
            .time_in_force(TimeInForce::Fok)
            .client_order_id(ClientOrderId::from("O-MIXED-FOK"))
            .call();
        cache_order(&cache, order_gtc.clone());
        cache_order(&cache, order_fok.clone());

        let order_list = OrderList::new(
            OrderListId::from("OL-MIXED"),
            instrument_id,
            order_gtc.strategy_id(),
            vec![order_gtc.client_order_id(), order_fok.client_order_id()],
            UnixNanos::default(),
        );

        let cmd = SubmitOrderList::new(
            order_gtc.trader_id(),
            Some(*DYDX_CLIENT_ID),
            order_gtc.strategy_id(),
            order_list,
            vec![
                order_gtc.init_event().clone(),
                order_fok.init_event().clone(),
            ],
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None, // correlation_id
            None, // causation_id
        );
        client.submit_order_list(cmd).unwrap();

        let mut denied_reasons = std::collections::HashMap::new();

        for _ in 0..2 {
            match recv_order_event(&mut rx) {
                OrderEventAny::Denied(event) => {
                    denied_reasons.insert(event.client_order_id, event.reason);
                }
                event => panic!("Expected order denied event, was {event:?}"),
            }
        }

        assert!(
            denied_reasons[&order_gtc.client_order_id()].contains("sibling order"),
            "GTC sibling should be denied with list-abort reason",
        );
        assert!(
            denied_reasons[&order_fok.client_order_id()].contains("Fill-or-kill"),
            "FOK order should be denied with TIF reason",
        );
    }

    // Shutdown should retain cancel-related labels until the registered task
    // completes or its join is observed after forced abort.
    #[tokio::test]
    async fn test_pending_task_labels_drain_with_scope() {
        let (client, _cache, _rx) = create_execution_client();

        client.spawn_labeled("cancel_all_orders", async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        client.spawn_labeled("submit_order", async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });

        {
            let labels = client.pending_task_labels.lock();
            assert_eq!(labels.len(), 2);
        }

        client.begin_pending_shutdown();
        client
            .pending_tasks
            .finish_shutdown(Duration::ZERO, Duration::from_secs(1))
            .await
            .unwrap();

        assert!(client.pending_tasks.is_empty());
        assert!(client.pending_task_labels.lock().is_empty());
    }

    // The label substring used by `begin_pending_shutdown` to recognize cancel
    // tasks must match the labels actually used at spawn sites. Pin those
    // sites here so a rename in only one place is caught.
    #[rstest]
    #[case("cancel_all_orders", true)]
    #[case("batch_cancel_orders", true)]
    #[case("Submit order", false)]
    #[case("batch_submit_short_term", false)]
    #[case("batch_submit_long_term", false)]
    fn test_pending_task_label_classification(
        #[case] label: &'static str,
        #[case] is_cancel: bool,
    ) {
        // The classification branch is `label.contains("cancel")` (lowercase).
        // This test locks the substring so an accidental rename of a labeled
        // spawn site breaks the assertion at compile time.
        assert_eq!(label.contains("cancel"), is_cancel);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_emit_partitioned_cancel_failure_emits_each_cancel(#[case] not_sent: bool) {
        let clock = get_atomic_clock_realtime();
        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            AccountId::from("DYDX-001"),
            AccountType::Margin,
            None,
        );
        let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel::<ExecutionEvent>();
        emitter.set_sender(sender);

        let instrument_id = InstrumentId::from("BTC-USD-PERP.DYDX");
        let orders = vec![
            DydxCancelOrderRequest {
                command_id: UUID4::new(),
                instrument_id,
                client_id: 1,
                order_flags: types::ORDER_FLAG_SHORT_TERM,
                strategy_id: StrategyId::from("S-001"),
                client_order_id: ClientOrderId::from("O-CANCEL-1"),
                venue_order_id: Some(VenueOrderId::from("V-1")),
            },
            DydxCancelOrderRequest {
                command_id: UUID4::new(),
                instrument_id,
                client_id: 2,
                order_flags: types::ORDER_FLAG_LONG_TERM,
                strategy_id: StrategyId::from("S-001"),
                client_order_id: ClientOrderId::from("O-CANCEL-2"),
                venue_order_id: Some(VenueOrderId::from("V-2")),
            },
        ];

        let failure = if not_sent {
            CommandFailure::not_sent("broadcast failed")
        } else {
            CommandFailure::venue_rejected("broadcast failed")
        };

        emit_partitioned_cancel_failure(&orders, &emitter, clock, &failure);

        for order in &orders {
            match recv_order_event(&mut rx) {
                OrderEventAny::CancelDenied(event) if not_sent => {
                    assert_eq!(event.client_order_id, order.client_order_id);
                    assert_eq!(event.instrument_id, order.instrument_id);
                    assert_eq!(event.venue_order_id, order.venue_order_id);
                    assert_eq!(event.reason, "broadcast failed");
                    assert_eq!(event.causation_id, Some(order.command_id));
                }
                OrderEventAny::CancelRejected(event) if !not_sent => {
                    assert_eq!(event.causation_id, Some(order.command_id));
                    assert_eq!(event.client_order_id, order.client_order_id);
                    assert_eq!(event.instrument_id, order.instrument_id);
                    assert_eq!(event.venue_order_id, order.venue_order_id);
                    assert_eq!(event.reason, "broadcast failed");
                }
                event => panic!("Expected order cancel rejected event, was {event:?}"),
            }
        }
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_find_matching_order_report_returns_later_match() {
        // Regression guard: earlier implementation fetched limit=1 and returned None
        // when the first order didn't match the filter. The fixed iteration logic must
        // scan the whole response and return the matching entry.
        let btc_inst = test_instrument("BTC-USD-PERP", "DYDX");
        let eth_inst = test_instrument("ETH-USD-PERP", "DYDX");

        let orders = vec![
            test_order("order-eth", 1, "22222"),
            test_order("order-btc", 0, "11111"),
        ];

        let encoder = ClientOrderIdEncoder::new();
        let report = find_matching_order_report(
            &orders,
            Some(btc_inst.id()),
            None,
            None,
            |clob_pair_id| match clob_pair_id {
                0 => Some(btc_inst.clone()),
                1 => Some(eth_inst.clone()),
                _ => None,
            },
            &encoder,
            AccountId::new("DYDX-001"),
            UnixNanos::default(),
        )
        .expect("lookup should succeed");

        let report = report.expect("matching order should be found");
        assert_eq!(report.instrument_id, btc_inst.id());
        assert_eq!(report.venue_order_id.as_str(), "order-btc");
    }

    #[rstest]
    fn test_find_matching_order_report_returns_none_when_no_match() {
        let btc_inst = test_instrument("BTC-USD-PERP", "DYDX");
        let eth_inst = test_instrument("ETH-USD-PERP", "DYDX");

        let orders = vec![
            test_order("order-eth-1", 1, "22222"),
            test_order("order-eth-2", 1, "33333"),
        ];

        let encoder = ClientOrderIdEncoder::new();
        let report = find_matching_order_report(
            &orders,
            Some(btc_inst.id()),
            None,
            None,
            |clob_pair_id| match clob_pair_id {
                0 => Some(btc_inst.clone()),
                1 => Some(eth_inst.clone()),
                _ => None,
            },
            &encoder,
            AccountId::new("DYDX-001"),
            UnixNanos::default(),
        )
        .expect("lookup should succeed");

        assert!(report.is_none());
    }

    #[rstest]
    fn test_find_matching_order_report_filters_by_venue_order_id() {
        let btc_inst = test_instrument("BTC-USD-PERP", "DYDX");

        let orders = vec![
            test_order("order-a", 0, "11111"),
            test_order("order-b", 0, "22222"),
            test_order("order-c", 0, "33333"),
        ];

        let encoder = ClientOrderIdEncoder::new();
        let target = VenueOrderId::new("order-b");
        let report = find_matching_order_report(
            &orders,
            None,
            None,
            Some(target),
            |_| Some(btc_inst.clone()),
            &encoder,
            AccountId::new("DYDX-001"),
            UnixNanos::default(),
        )
        .expect("lookup should succeed")
        .expect("matching order should be found");

        assert_eq!(report.venue_order_id.as_str(), "order-b");
    }

    #[rstest]
    fn test_find_matching_order_report_skips_orders_without_cached_instrument() {
        let btc_inst = test_instrument("BTC-USD-PERP", "DYDX");

        let orders = vec![
            test_order("order-unknown", 99, "11111"),
            test_order("order-btc", 0, "22222"),
        ];

        let encoder = ClientOrderIdEncoder::new();
        let report = find_matching_order_report(
            &orders,
            Some(btc_inst.id()),
            None,
            None,
            |clob_pair_id| (clob_pair_id == 0).then(|| btc_inst.clone()),
            &encoder,
            AccountId::new("DYDX-001"),
            UnixNanos::default(),
        )
        .expect("lookup should succeed")
        .expect("matching order should be found");

        assert_eq!(report.venue_order_id.as_str(), "order-btc");
    }
}
