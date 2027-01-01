// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Tests for Interactive Brokers execution client behavior.

use std::{cell::RefCell, rc::Rc, str::FromStr};

use ibapi::{
    contracts::{
        Contract, Currency as IBCurrency, Exchange, LegAction, OptionRight, SecurityType,
        Symbol as IBSymbol,
    },
    orders::{
        CommissionReport, Execution, ExecutionData, ExecutionSide, Executions, Liquidity,
        Order as IBOrder, OrderData as IBOrderData, OrderState, OrderStatus as IBOrderStatus,
        OrderStatusKind, OrderUpdate,
    },
};
use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    live::{runner::replace_exec_event_sender, sender::EventSender},
    msgbus::{publish_instrument, switchboard::get_instrument_topic},
};
use nautilus_core::Params;
use nautilus_execution::engine::ExecutionEngine;
use nautilus_live::{
    ExecutionClientCore,
    execution::failure::CommandFailure,
    manager::{ExecutionManager, ExecutionManagerConfig},
};
use nautilus_model::{
    accounts::{AccountAny, MarginAccount},
    enums::{
        AccountType, AssetClass, OmsType, OrderSide, OrderType, PositionSide, TimeInForce,
        TriggerType,
    },
    events::{AccountState, OrderDeniedReason, OrderInitialized},
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, OrderListId, StrategyId, Symbol, TradeId, TraderId,
        Venue, VenueOrderId,
    },
    instruments::{
        CurrencyPair, FuturesContract, InstrumentAny, OptionSpread,
        stubs::{equity_aapl, equity_aapl_itch},
    },
    orders::{OrderList, builder::OrderTestBuilder},
    reports::PositionStatusReport,
    types::{Currency, Money, Price, Quantity},
};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use ustr::Ustr;

use super::*;
use crate::{
    common::consts::{IB_CLIENT_ID, IB_VENUE},
    config::InteractiveBrokersInstrumentProviderConfig,
    execution::{
        account::check_external_position_change,
        parse::{FillEvidence, MissingCommission},
        reports::FillReportCollector,
        updates::{OrderUpdateLoopOutcome, RebindDelays},
    },
    stubs::ChannelSubscription,
};

const NATIVE_CLIENT_ID: i32 = 1;

fn create_test_instrument_provider() -> Arc<InteractiveBrokersInstrumentProvider> {
    let config = InteractiveBrokersInstrumentProviderConfig::default();
    Arc::new(InteractiveBrokersInstrumentProvider::new(config).unwrap())
}

fn create_test_execution_client() -> (
    InteractiveBrokersExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("IB-001");
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id,
        *IB_CLIENT_ID,
        *IB_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );
    let instrument_provider = create_test_instrument_provider();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    replace_exec_event_sender(tx);
    let client = InteractiveBrokersExecutionClient::new(
        core,
        InteractiveBrokersExecutionClientConfig::default(),
        instrument_provider,
    )
    .unwrap();

    (client, rx, cache)
}

fn create_test_spread_instrument() -> InstrumentId {
    InstrumentId::new(
        Symbol::from("(1)SPY C400___((1))SPY C410"),
        Venue::from("SMART"),
    )
}

#[rstest]
#[case::new_occ("AAPL  270115C00150000", "OPRA", "XCBO", true, false)]
#[case::legacy_occ("AAPL  270115C00150000", "OPRA", "XCBO", false, true)]
#[case::raw("AAPL=STK", "NASDAQ", "XNAS", false, true)]
fn test_bulk_position_coverage_for_non_owner_listing(
    #[case] symbol: &str,
    #[case] owner_venue: &str,
    #[case] alias_venue: &str,
    #[case] qualified_by_id: bool,
    #[case] alias_covered: bool,
) {
    let (client, _, _) = create_test_execution_client();
    let mut owner = nautilus_model::instruments::stubs::option_contract_appl();
    owner.id = InstrumentId::new(Symbol::from(symbol), Venue::from(owner_venue));
    let owner_id = owner.id;
    let mut alias = owner.clone();
    alias.id = InstrumentId::new(owner.id.symbol, Venue::from(alias_venue));
    let alias_id = alias.id;
    if qualified_by_id {
        alias.info = Some(Params::new(
            [(
                crate::providers::instruments::OCC_LISTING_BY_ID.to_string(),
                serde_json::Value::Bool(true),
            )]
            .into(),
        ));
    }

    client
        .instrument_provider
        .insert_test_instrument(alias.into(), 1001, 1);
    client
        .instrument_provider
        .insert_test_instrument(owner.into(), 1001, 1);

    assert!(client.provides_bulk_position_coverage(owner_id));
    assert_eq!(
        client.provides_bulk_position_coverage(alias_id),
        alias_covered
    );
}

fn create_test_leg_instrument() -> InstrumentId {
    InstrumentId::new(Symbol::from("SPY C400"), Venue::from("SMART"))
}

fn create_test_stock_instrument() -> InstrumentId {
    InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"))
}

fn create_test_limit_order(client_order_id: ClientOrderId) -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(create_test_stock_instrument())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from(1))
        .submit(true)
        .build()
}

fn awaiting_submission(order: &OrderAny) -> AwaitingSubmission {
    AwaitingSubmission {
        trader_id: order.trader_id(),
        strategy_id: order.strategy_id(),
        instrument_id: order.instrument_id(),
        order_side: order.order_side(),
    }
}

fn create_tracked_order_context(
    client_order_id: ClientOrderId,
    instrument_id: InstrumentId,
) -> TrackedOrder {
    TrackedOrder {
        client_order_id,
        trader_id: TraderId::from("TRADER-001"),
        strategy_id: StrategyId::from("STRATEGY-001"),
        instrument_id,
        order_side: OrderSide::Buy,
        order_type: OrderType::Limit,
        accepted: false,
        avg_px: None,
        pending_cancel: false,
        pending_cancel_command_id: None,
        pending_cancel_ambiguous: false,
        pending_modify: None,
        perm_id: 0,
        spread_fill_ids: ahash::AHashSet::new(),
        spread_fills_held: HeldSpreadFills::default(),
        last_update: None,
    }
}

fn insert_tracked_order(orders: &OrderTracker, order_id: i32, order: TrackedOrder) {
    let mut state = orders.lock().unwrap();
    state.order_id_map.insert(order.client_order_id, order_id);
    state
        .venue_order_id_map
        .insert(order_id, order.client_order_id);
    state.active_orders.insert(order_id, order);
}

struct SubmitTrackingState(OrderTracker);

impl SubmitTrackingState {
    fn new() -> Self {
        Self(OrderTracker::new(NATIVE_CLIENT_ID))
    }

    fn cache(
        &self,
        order_id: i32,
        client_order_id: ClientOrderId,
        instrument_id: InstrumentId,
        trader_id: TraderId,
        strategy_id: StrategyId,
    ) {
        self.0.lock().unwrap().track_order(
            order_id,
            TrackedOrder::new(
                client_order_id,
                trader_id,
                strategy_id,
                instrument_id,
                OrderSide::Buy,
                OrderType::Limit,
            ),
        );
    }

    fn assert_active(
        &self,
        order_id: i32,
        client_order_id: ClientOrderId,
        instrument_id: InstrumentId,
        trader_id: TraderId,
        strategy_id: StrategyId,
        accepted: bool,
    ) {
        let state = self.0.lock().unwrap();
        assert_eq!(state.order_id_map.get(&client_order_id), Some(&order_id));
        assert_eq!(
            state.venue_order_id_map.get(&order_id),
            Some(&client_order_id)
        );
        let context = state.active_orders.get(&order_id).unwrap();
        assert_eq!(context.client_order_id, client_order_id);
        assert_eq!(context.instrument_id, instrument_id);
        assert_eq!(context.trader_id, trader_id);
        assert_eq!(context.strategy_id, strategy_id);
        assert_eq!(context.order_side, OrderSide::Buy);
        assert_eq!(context.order_type, OrderType::Limit);
        assert_eq!(context.accepted, accepted);
        assert_eq!(context.avg_px, None);
        assert!(state.terminal_orders.get(&order_id).is_none());
    }

    fn emit_accepted(
        &self,
        order_id: i32,
        account_id: AccountId,
        exec_sender: &EventSender<ExecutionEvent>,
    ) -> bool {
        InteractiveBrokersExecutionClient::emit_order_accepted_if_needed(
            order_id,
            VenueOrderId::from(order_id.to_string()),
            account_id,
            UnixNanos::new(29),
            &self.0,
            exec_sender,
        )
        .unwrap()
    }

    fn assert_absent(&self, order_id: i32, client_order_id: ClientOrderId) {
        let state = self.0.lock().unwrap();
        assert_eq!(state.order_id_map.get(&client_order_id), None);
        assert_eq!(state.venue_order_id_map.get(&order_id), None);
        assert!(state.active_orders.get(&order_id).is_none());
        assert!(state.terminal_orders.get(&order_id).is_none());
    }
}

async fn process_submitted_status(
    order_id: i32,
    state: &SubmitTrackingState,
    exec_sender: &EventSender<ExecutionEvent>,
) {
    InteractiveBrokersExecutionClient::handle_order_status(
        &create_test_order_status(order_id, "Submitted"),
        &state.0,
        &create_test_instrument_provider(),
        exec_sender,
        UnixNanos::new(27),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        None,
    )
    .await
    .unwrap();
}

fn next_order_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> OrderEventAny {
    match rx.try_recv().unwrap() {
        ExecutionEvent::Order(event) => event,
        event => panic!("Expected order event, was {event:?}"),
    }
}

#[rstest]
#[case(1, 0, 1)]
#[case(1, 310, 310_000_001)]
#[case(42, 1_402, 402_000_042)]
#[case(310_000_123, 402, 402_000_123)]
#[case(402_999_999, 402, 402_999_999)]
#[case(1, -12, 12_000_001)]
fn apply_client_order_id_floor(
    #[case] next_id: i32,
    #[case] client_id: i32,
    #[case] expected: i32,
) {
    assert_eq!(
        InteractiveBrokersExecutionClient::apply_client_order_id_floor(next_id, client_id).unwrap(),
        expected
    );
}

#[rstest]
#[case::partition_ceiling(403_000_000, 402)]
#[case::higher_partition(450_000_123, 402)]
#[case::issue_5277(770_000_006, 7760)]
fn apply_client_order_id_floor_rejects_next_id_above_partition(
    #[case] next_id: i32,
    #[case] client_id: i32,
) {
    let error = InteractiveBrokersExecutionClient::apply_client_order_id_floor(next_id, client_id)
        .unwrap_err()
        .to_string();

    assert!(error.contains(&next_id.to_string()), "{error}");
    assert!(error.contains(&client_id.to_string()), "{error}");
}

#[rstest]
#[case::lower_next_id_without_used_ids(750_000_006, None, 760_000_006)]
#[case::lower_next_id_below_used_ids(750_000_006, Some(760_000_017), 760_000_018)]
#[case::own_next_id_above_used_ids(760_000_020, Some(760_000_017), 760_000_020)]
fn initial_order_id_clears_used_order_ids(
    #[case] next_id: i32,
    #[case] highest_used_order_id: Option<i32>,
    #[case] expected: i32,
) {
    assert_eq!(
        InteractiveBrokersExecutionClient::initial_order_id(next_id, 7760, highest_used_order_id)
            .unwrap(),
        expected
    );
}

// IB reported next valid ID 770000006 for client 7760 and refused 760002000 with 103 (#5277)
#[rstest]
#[case::without_used_ids(None)]
#[case::with_used_ids(Some(760_000_017))]
fn initial_order_id_rejects_next_id_above_partition(#[case] highest_used_order_id: Option<i32>) {
    assert!(
        InteractiveBrokersExecutionClient::initial_order_id(
            770_000_006,
            7760,
            highest_used_order_id
        )
        .is_err()
    );
}

fn create_test_completed_order(order_id: i32, client_id: i32) -> IBOrderData {
    let mut data = create_test_open_order(-1, "Cancelled", "");
    data.order.order_id = order_id;
    data.order.client_id = client_id;
    data
}

#[rstest]
#[case::own_partition(vec![(760_000_015, 7760), (760_000_017, 7760)], Some(760_000_017))]
#[case::other_client_in_partition(vec![(760_000_015, 7760), (760_000_030, 1760)], Some(760_000_015))]
#[case::other_partition(vec![(770_000_005, 7770)], None)]
#[case::unset_order_id(vec![(0, 7760)], None)]
#[tokio::test]
async fn highest_completed_order_id_reads_client_partition(
    #[case] orders: Vec<(i32, i32)>,
    #[case] expected: Option<i32>,
) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    for (order_id, client_id) in orders {
        sender
            .send(Ok(Orders::OrderData(create_test_completed_order(
                order_id, client_id,
            ))))
            .unwrap();
    }
    drop(sender);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    let highest = InteractiveBrokersExecutionClient::highest_completed_order_id(
        ChannelSubscription::new(receiver),
        7760,
        deadline,
    )
    .await
    .unwrap();

    assert_eq!(highest, expected);
}

#[rstest]
#[tokio::test]
async fn highest_completed_order_id_fails_on_interrupted_snapshot() {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    sender
        .send(Ok(Orders::OrderData(create_test_completed_order(
            760_000_015,
            7760,
        ))))
        .unwrap();
    sender.send(Err(ibapi::Error::ConnectionReset)).unwrap();
    drop(sender);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    let result = InteractiveBrokersExecutionClient::highest_completed_order_id(
        ChannelSubscription::new(receiver),
        7760,
        deadline,
    )
    .await;

    assert_eq!(
        result.unwrap_err().to_string(),
        "Failed to read completed orders for next order ID initialization"
    );
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn highest_completed_order_id_fails_on_stalled_snapshot() {
    // The sender stays open, so the snapshot never reaches its end marker
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    sender
        .send(Ok(Orders::OrderData(create_test_completed_order(
            760_000_015,
            7760,
        ))))
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    let result = InteractiveBrokersExecutionClient::highest_completed_order_id(
        ChannelSubscription::new(receiver),
        7760,
        deadline,
    )
    .await;

    assert_eq!(
        result.unwrap_err().to_string(),
        "Timeout reading completed orders for next order ID initialization"
    );
    assert_eq!(tokio::time::Instant::now(), deadline);
}

fn create_test_snapshot_with_notice(
    code: i32,
    message: &str,
) -> impl futures_util::Stream<Item = Result<SubscriptionItem<Orders>, ibapi::Error>> + Unpin {
    futures_util::stream::iter(vec![
        Ok(SubscriptionItem::Data(Orders::OrderData(
            create_test_completed_order(760_000_015, 7760),
        ))),
        Ok(SubscriptionItem::Notice(ibapi::Notice {
            request_id: None,
            code,
            message: message.to_string(),
            error_time: None,
            advanced_order_reject_json: String::new(),
        })),
        Ok(SubscriptionItem::Data(Orders::OrderData(
            create_test_completed_order(760_000_016, 7760),
        ))),
    ])
}

#[rstest]
#[tokio::test]
async fn highest_completed_order_id_fails_on_dropped_records() {
    let snapshot = create_test_snapshot_with_notice(
        ibapi::SUBSCRIPTION_LAG_CODE,
        "order stream fell behind; 3 frames dropped",
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    let result =
        InteractiveBrokersExecutionClient::highest_completed_order_id(snapshot, 7760, deadline)
            .await;

    let error = result.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Failed to read completed orders for next order ID initialization"
    );
    assert_eq!(
        error.root_cause().to_string(),
        "Completed orders snapshot dropped records: [-6] order stream fell behind; 3 frames dropped"
    );
}

#[rstest]
#[tokio::test]
async fn highest_completed_order_id_reads_past_warning_notice() {
    let snapshot = create_test_snapshot_with_notice(2109, "Order Event Warning");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    let highest =
        InteractiveBrokersExecutionClient::highest_completed_order_id(snapshot, 7760, deadline)
            .await
            .unwrap();

    assert_eq!(highest, Some(760_000_016));
}

#[rstest]
fn stop_cancels_execution_lifecycle_and_aborts_tracked_tasks() {
    let (mut client, _receiver, _cache) = create_test_execution_client();
    client.session_established.store(true, Ordering::Relaxed);
    client.core.set_session_established();
    let cancellation = client.pending_tasks.cancellation_token();
    client
        .pending_tasks
        .spawn(async { std::future::pending::<()>().await })
        .unwrap();

    ExecutionClient::stop(&mut client).unwrap();

    assert!(cancellation.is_cancelled());
    assert!(!client.pending_tasks.is_open());
    assert!(!client.session_established.load(Ordering::Relaxed));
    assert!(!client.core.session_established());
}

#[rstest]
fn order_id_partition_rejects_foreign_open_order() {
    assert!(InteractiveBrokersExecutionClient::is_order_id_in_client_partition(402_000_123, 402));
    assert!(!InteractiveBrokersExecutionClient::is_order_id_in_client_partition(450_000_123, 402));
}

#[rstest]
fn new_derives_ib_account_from_configured_code_for_non_default_client_name() {
    let core = ExecutionClientCore::new(
        TraderId::from("TESTER-001"),
        ClientId::from("IB-TEST"),
        *IB_VENUE,
        OmsType::Netting,
        AccountId::from("IB-TEST-U7654321"),
        AccountType::Margin,
        None,
        Rc::new(RefCell::new(Cache::default())),
    );

    let config = InteractiveBrokersExecutionClientConfig {
        account_id: Some(String::from("U7654321")),
        ..Default::default()
    };

    let client =
        InteractiveBrokersExecutionClient::new(core, config, create_test_instrument_provider())
            .unwrap();

    assert_eq!(client.core.account_id, AccountId::from("IB-TEST-U7654321"));
    assert_eq!(client.ib_account, Ustr::from("U7654321"));
}

#[rstest]
fn execution_filter_uses_raw_ib_account_code() {
    let filter = InteractiveBrokersExecutionClient::execution_filter(Ustr::from("DU123456"), None);

    assert_eq!(filter.client_id, None);
    assert_eq!(filter.account_code, "DU123456");
    assert_eq!(filter.time, "");
    assert_eq!(filter.symbol, "");
    assert_eq!(filter.security_type, "");
    assert_eq!(filter.exchange, "");
    assert_eq!(filter.side, None);
    assert_eq!(filter.last_n_days, 0);
    assert!(filter.specific_dates.is_empty());
}

#[rstest]
fn ib_order_selector_parses_numeric_venue_order_id() {
    let selector = IbOrderSelector::from_venue_order_id(&VenueOrderId::from("123")).unwrap();

    assert_eq!(selector, IbOrderSelector::OrderId(123));
    assert!(selector.matches(123, 456));
    assert!(!selector.matches(124, 456));
    assert_eq!(selector.venue_order_id(), VenueOrderId::from("123"));
}

#[rstest]
fn ib_order_selector_parses_perm_venue_order_id() {
    let selector = IbOrderSelector::from_venue_order_id(&VenueOrderId::from("PERM-456")).unwrap();

    assert_eq!(selector, IbOrderSelector::PermId(456));
    assert!(selector.matches(0, 456));
    assert!(selector.matches(123, 456));
    assert!(!selector.matches(123, 457));
    assert_eq!(selector.venue_order_id(), VenueOrderId::from("PERM-456"));
}

#[rstest]
#[case(
    "PERM-invalid",
    "Failed to parse venue_order_id \"PERM-invalid\" as IB perm_id"
)]
#[case("invalid", "Failed to parse venue_order_id \"invalid\" as IB order_id")]
fn ib_order_selector_rejects_invalid_venue_order_id(
    #[case] venue_order_id: &str,
    #[case] expected: &str,
) {
    let result = IbOrderSelector::from_venue_order_id(&VenueOrderId::from(venue_order_id));

    assert_eq!(result.unwrap_err().to_string(), expected);
}

#[rstest]
#[case::tracked(false, IbOrderSelector::OrderId(123))]
#[case::duplicate_member(true, IbOrderSelector::PermId(789))]
fn cancel_selector_prefers_tracked_order_id(
    #[case] duplicate_member: bool,
    #[case] expected: IbOrderSelector,
) {
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let mut tracked = create_tracked_order_context(client_order_id, instrument_id);
    tracked.perm_id = 789;

    if duplicate_member {
        orders
            .lock()
            .unwrap()
            .auxiliary_orders
            .insert(client_order_id, tracked);
    } else {
        insert_tracked_order(&orders, 123, tracked);
    }

    let selector = orders
        .lock()
        .unwrap()
        .cancel_selector(client_order_id, Some(&VenueOrderId::from("PERM-456")))
        .unwrap();

    assert_eq!(selector, Some(expected));
}

#[rstest]
fn cancel_selector_falls_back_to_venue_order_id() {
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);

    let selector = orders
        .lock()
        .unwrap()
        .cancel_selector(client_order_id, Some(&VenueOrderId::from("PERM-456")))
        .unwrap();

    assert_eq!(selector, Some(IbOrderSelector::PermId(456)));
}

#[rstest]
#[case(false, true)]
#[case(true, false)]
fn active_open_order_excludes_deactivated_records(
    #[case] deactivate: bool,
    #[case] expected: bool,
) {
    let order = IBOrder {
        deactivate,
        ..Default::default()
    };

    assert_eq!(
        InteractiveBrokersExecutionClient::is_active_open_order(&order),
        expected
    );
}

#[rstest]
fn order_submit_error_classifies_by_delivery_evidence() {
    let invalid = ibapi::Error::InvalidArgument("invalid quantity".to_string());
    let unsupported = ibapi::Error::ServerVersion(100, 99, "feature".to_string());

    let rejection = ibapi::Error::Notice(ibapi::Notice {
        request_id: None,
        code: 201,
        message: "Order rejected".to_string(),
        error_time: None,
        advanced_order_reject_json: String::new(),
    });

    let cancellation = ibapi::Error::Notice(ibapi::Notice {
        request_id: None,
        code: 202,
        message: "Order cancelled".to_string(),
        error_time: None,
        advanced_order_reject_json: String::new(),
    });

    assert_eq!(
        InteractiveBrokersExecutionClient::classify_order_submit_error(&invalid),
        CommandFailure::not_sent(invalid.to_string())
    );
    assert_eq!(
        InteractiveBrokersExecutionClient::classify_order_submit_error(&unsupported),
        CommandFailure::not_sent(unsupported.to_string())
    );
    assert_eq!(
        InteractiveBrokersExecutionClient::classify_order_submit_error(&rejection),
        CommandFailure::venue_rejected(rejection.to_string())
    );
    assert_eq!(
        InteractiveBrokersExecutionClient::classify_order_submit_error(&cancellation),
        CommandFailure::ambiguous(cancellation.to_string())
    );

    for ambiguous in [
        ibapi::Error::ConnectionReset,
        ibapi::Error::EndOfStream,
        ibapi::Error::Io(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "partial write",
        )),
        ibapi::Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "write timed out",
        )),
    ] {
        assert_eq!(
            InteractiveBrokersExecutionClient::classify_order_submit_error(&ambiguous),
            CommandFailure::ambiguous(ambiguous.to_string())
        );
    }

    assert!(InteractiveBrokersExecutionClient::is_definitive_order_submit_error(&invalid));
    assert!(InteractiveBrokersExecutionClient::is_definitive_order_submit_error(&unsupported));
    assert!(
        !InteractiveBrokersExecutionClient::is_definitive_order_submit_error(
            &ibapi::Error::ConnectionReset
        )
    );
}

#[rstest]
fn single_submit_definitive_failure_rejects_and_removes_tracking() {
    let state = SubmitTrackingState::new();
    let order_id = 7101;
    let client_order_id = ClientOrderId::from("O-SINGLE-NOT-SENT");
    let instrument_id = InstrumentId::new(Symbol::from("MSFT"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-SINGLE-001");
    let strategy_id = StrategyId::from("STRATEGY-SINGLE-001");
    let account_id = AccountId::from("IB-SINGLE-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
    );

    let result = InteractiveBrokersExecutionClient::handle_order_submit_failure(
        &ibapi::Error::InvalidArgument("quantity must be positive".to_string()),
        "Failed to submit order",
        order_id,
        account_id,
        UnixNanos::new(19),
        &state.0,
        &exec_sender.into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        None,
    );

    assert_eq!(
        result.unwrap_err().to_string(),
        "Failed to submit order: InvalidArgument: quantity must be positive"
    );
    state.assert_absent(order_id, client_order_id);

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.trader_id, trader_id);
            assert_eq!(event.strategy_id, strategy_id);
            assert_eq!(event.instrument_id, instrument_id);
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.account_id, account_id);
            assert_eq!(
                event.reason,
                "Failed to submit order: InvalidArgument: quantity must be positive"
            );
            assert_eq!(event.ts_event, UnixNanos::new(19));
            assert!(!event.reconciliation);
            assert!(!event.due_post_only);
        }
        event => panic!("Expected rejected order event, was {event:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());
}

#[tokio::test]
async fn single_submit_ambiguous_failure_retains_tracking_for_status_resolution() {
    let state = SubmitTrackingState::new();
    let order_id = 7102;
    let client_order_id = ClientOrderId::from("O-SINGLE-AMBIGUOUS");
    let instrument_id = InstrumentId::new(Symbol::from("NVDA"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-SINGLE-002");
    let strategy_id = StrategyId::from("STRATEGY-SINGLE-002");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
    );

    let result = InteractiveBrokersExecutionClient::handle_order_submit_failure(
        &ibapi::Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "socket write timed out",
        )),
        "Failed to submit order",
        order_id,
        AccountId::from("IB-001"),
        UnixNanos::new(23),
        &state.0,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        None,
    );

    assert_eq!(
        result.unwrap_err().to_string(),
        "Failed to submit order; outcome is unknown after possible transmission: socket write timed out"
    );
    assert!(exec_receiver.try_recv().is_err());
    state.assert_active(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
        false,
    );

    process_submitted_status(order_id, &state, &exec_sender.clone().into()).await;

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Accepted(event)) => {
            assert_eq!(event.trader_id, trader_id);
            assert_eq!(event.strategy_id, strategy_id);
            assert_eq!(event.instrument_id, instrument_id);
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(
                event.venue_order_id,
                VenueOrderId::from(order_id.to_string())
            );
            assert_eq!(event.account_id, AccountId::from("IB-001"));
            assert_eq!(event.ts_event, UnixNanos::new(27));
        }
        event => panic!("Expected accepted order event, was {event:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());
    state.assert_active(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
        true,
    );
}

#[tokio::test]
async fn inactive_order_status_emits_rejected_before_terminal_eviction() {
    let state = SubmitTrackingState::new();
    let order_id = 7103;
    let client_order_id = ClientOrderId::from("O-SINGLE-INACTIVE");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-SINGLE-003");
    let strategy_id = StrategyId::from("STRATEGY-SINGLE-003");
    let account_id = AccountId::from("IB-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
    );
    let mut status = create_test_order_status(order_id, "Inactive");
    status.why_held = "Order rejected by venue".to_string();

    InteractiveBrokersExecutionClient::handle_order_status(
        &status,
        &state.0,
        &create_test_instrument_provider(),
        &exec_sender.clone().into(),
        UnixNanos::new(41),
        account_id,
        Ustr::from("001"),
        None,
    )
    .await
    .unwrap();

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.trader_id, trader_id);
            assert_eq!(event.strategy_id, strategy_id);
            assert_eq!(event.instrument_id, instrument_id);
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.account_id, account_id);
            assert_eq!(event.reason.as_str(), "Order rejected by venue");
            assert_eq!(event.ts_event, UnixNanos::new(41));
            assert_eq!(event.ts_init, UnixNanos::new(41));
            assert!(!event.reconciliation);
            assert!(!event.due_post_only);
        }
        event => panic!("Expected rejected order event, was {event:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());
    let tracker = state.0.lock().unwrap();
    assert_eq!(tracker.order_id_map.get(&client_order_id), None);
    assert_eq!(tracker.venue_order_id_map.get(&order_id), None);
    assert!(tracker.active_orders.get(&order_id).is_none());
    assert_eq!(
        tracker
            .terminal_orders
            .get(&order_id)
            .map(|context| context.client_order_id),
        Some(client_order_id)
    );
}

#[rstest]
#[tokio::test]
async fn inactive_partially_filled_order_emits_canceled() {
    let state = SubmitTrackingState::new();
    let order_id = 7104;
    let client_order_id = ClientOrderId::from("O-PARTIAL-INACTIVE");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-SINGLE-004");
    let strategy_id = StrategyId::from("STRATEGY-SINGLE-004");
    let account_id = AccountId::from("IB-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
    );

    let mut status = create_test_order_status(order_id, "Inactive");
    status.filled = 1.0;
    status.remaining = 1.0;
    status.why_held = "Order inactive after partial fill".to_string();

    InteractiveBrokersExecutionClient::handle_order_status(
        &status,
        &state.0,
        &create_test_instrument_provider(),
        &exec_sender.clone().into(),
        UnixNanos::new(42),
        account_id,
        Ustr::from("001"),
        None,
    )
    .await
    .unwrap();

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Canceled(event)) => {
            assert_eq!(event.trader_id, trader_id);
            assert_eq!(event.strategy_id, strategy_id);
            assert_eq!(event.instrument_id, instrument_id);
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.account_id, Some(account_id));
            assert_eq!(event.ts_event, UnixNanos::new(42));
        }
        event => panic!("Expected canceled order event, was {event:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());
}

#[rstest]
#[case::pending_modify(true, 0.0)]
#[case::no_pending_modify(false, 0.0)]
#[case::partially_filled_pending_modify(true, 1.0)]
#[tokio::test]
async fn inactive_accepted_order_stays_working(#[case] pending_modify: bool, #[case] filled: f64) {
    let state = SubmitTrackingState::new();
    let order_id = 7105;
    let client_order_id = ClientOrderId::from("O-ACCEPTED-INACTIVE");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-SINGLE-005");
    let strategy_id = StrategyId::from("STRATEGY-SINGLE-005");
    let account_id = AccountId::from("IB-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
    );
    {
        let mut tracker = state.0.lock().unwrap();
        let order = tracker.active_orders.get_mut(&order_id).unwrap();
        order.accepted = true;
        order.pending_modify = pending_modify.then_some(PendingModifyValues {
            total_quantity: Some(1.0),
            limit_price: Some(5000.0),
            aux_price: None,
            trail_stop_price: None,
            command_id: None,
        });
    }

    let mut status = create_test_order_status(order_id, "Inactive");
    status.why_held = "Modify refused by venue".to_string();
    status.filled = filled;

    InteractiveBrokersExecutionClient::handle_order_status(
        &status,
        &state.0,
        &create_test_instrument_provider(),
        &exec_sender.clone().into(),
        UnixNanos::new(46),
        account_id,
        Ustr::from("001"),
        None,
    )
    .await
    .unwrap();

    if pending_modify {
        match exec_receiver.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) => {
                assert_eq!(event.trader_id, trader_id);
                assert_eq!(event.strategy_id, strategy_id);
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.account_id, Some(account_id));
                assert_eq!(event.reason.as_str(), "Modify refused by venue");
                assert_eq!(event.ts_event, UnixNanos::new(46));
            }
            event => panic!("Expected modify rejected event, was {event:?}"),
        }
    }

    assert!(exec_receiver.try_recv().is_err());
    state.assert_active(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
        true,
    );
    let tracker = state.0.lock().unwrap();
    assert!(tracker.active_orders[&order_id].pending_modify.is_none());
}

#[rstest]
fn order_notice_rejection_emits_terminal_event_after_informational_notices() {
    let state = SubmitTrackingState::new();
    let order_id = 7104;
    let client_order_id = ClientOrderId::from("O-SINGLE-NOTICE");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-SINGLE-004");
    let strategy_id = StrategyId::from("STRATEGY-SINGLE-004");
    let account_id = AccountId::from("IB-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
    );

    for notice in [
        Notice {
            request_id: Some(order_id),
            code: 2109,
            message: "Order event attribute ignored".to_string(),
            error_time: None,
            advanced_order_reject_json: String::new(),
        },
        Notice {
            request_id: Some(order_id),
            code: 399,
            message: "Order Message:\nSELL 1 ES DEC'26\nWarning: Your order will not be placed at the exchange until 2026-08-17 08:30:00 US/Central.".to_string(),
            error_time: None,
            advanced_order_reject_json: String::new(),
        },
        Notice {
            request_id: Some(order_id),
            code: 202,
            message: "Order cancelled".to_string(),
            error_time: None,
            advanced_order_reject_json: String::new(),
        },
        Notice {
            request_id: None,
            code: 201,
            message: "Request-less rejection".to_string(),
            error_time: None,
            advanced_order_reject_json: String::new(),
        },
    ] {
        InteractiveBrokersExecutionClient::handle_order_notice(
            &notice,
            &state.0,
            &exec_sender.clone().into(),
            UnixNanos::new(42),
            account_id,
            None,
        )
        .unwrap();
    }

    assert!(exec_receiver.try_recv().is_err());
    state.assert_active(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
        false,
    );

    let rejection = Notice {
        request_id: Some(order_id),
        code: 201,
        message: "Order rejected: insufficient margin".to_string(),
        error_time: None,
        advanced_order_reject_json: r#"{"errorCode":"IBDBUYTX"}"#.to_string(),
    };

    InteractiveBrokersExecutionClient::handle_order_notice(
        &rejection,
        &state.0,
        &exec_sender.into(),
        UnixNanos::new(43),
        account_id,
        None,
    )
    .unwrap();

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.trader_id, trader_id);
            assert_eq!(event.strategy_id, strategy_id);
            assert_eq!(event.instrument_id, instrument_id);
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.account_id, account_id);
            assert_eq!(event.reason.as_str(), "Order rejected: insufficient margin");
            assert_eq!(event.ts_event, UnixNanos::new(43));
            assert_eq!(event.ts_init, UnixNanos::new(43));
            assert!(!event.reconciliation);
            assert!(!event.due_post_only);
        }
        event => panic!("Expected rejected order event, was {event:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());
    let tracker = state.0.lock().unwrap();
    assert_eq!(tracker.order_id_map.get(&client_order_id), None);
    assert_eq!(tracker.venue_order_id_map.get(&order_id), None);
    assert!(tracker.active_orders.get(&order_id).is_none());
    assert_eq!(
        tracker
            .terminal_orders
            .get(&order_id)
            .map(|context| context.client_order_id),
        Some(client_order_id)
    );
}

#[rstest]
fn order_notice_sub_200_error_rejects_pre_acceptance_order() {
    let state = SubmitTrackingState::new();
    let order_id = 7105;
    let client_order_id = ClientOrderId::from("O-SUB-200");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-SUB-200");
    let strategy_id = StrategyId::from("STRATEGY-SUB-200");
    let account_id = AccountId::from("IB-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
    );

    let notice = Notice {
        request_id: Some(order_id),
        code: 110,
        message: "The price does not conform to the minimum price variation".to_string(),
        error_time: None,
        advanced_order_reject_json: String::new(),
    };

    InteractiveBrokersExecutionClient::handle_order_notice(
        &notice,
        &state.0,
        &exec_sender.into(),
        UnixNanos::new(44),
        account_id,
        None,
    )
    .unwrap();

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.account_id, account_id);
            assert_eq!(
                event.reason.as_str(),
                "The price does not conform to the minimum price variation"
            );
            assert_eq!(event.ts_event, UnixNanos::new(44));
        }
        event => panic!("Expected rejected order event, was {event:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());

    let tracker = state.0.lock().unwrap();
    assert!(tracker.active_orders.get(&order_id).is_none());
    assert_eq!(
        tracker
            .terminal_orders
            .get(&order_id)
            .map(|context| context.client_order_id),
        Some(client_order_id)
    );
}

#[rstest]
#[case(354)]
#[case(366)]
fn order_notice_request_error_rejects_pre_acceptance_order(#[case] code: i32) {
    let state = SubmitTrackingState::new();
    let order_id = 7106;
    let client_order_id = ClientOrderId::from("O-REQ-ERR");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let account_id = AccountId::from("IB-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        TraderId::from("TRADER-REQ-ERR"),
        StrategyId::from("STRATEGY-REQ-ERR"),
    );

    // ibapi 5.0 classifies these codes as `RequestError`, not `OrderRejection`.
    let notice = Notice {
        request_id: Some(order_id),
        code,
        message: "Requested market data is not subscribed".to_string(),
        error_time: None,
        advanced_order_reject_json: String::new(),
    };
    assert_eq!(notice.category(), ibapi::NoticeCategory::RequestError);

    InteractiveBrokersExecutionClient::handle_order_notice(
        &notice,
        &state.0,
        &exec_sender.into(),
        UnixNanos::new(45),
        account_id,
        None,
    )
    .unwrap();

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.account_id, account_id);
        }
        event => panic!("Expected rejected order event, was {event:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());
    assert!(
        state
            .0
            .lock()
            .unwrap()
            .active_orders
            .get(&order_id)
            .is_none()
    );
}

#[rstest]
fn order_notice_for_accepted_order_with_pending_modify_emits_modify_rejected() {
    let state = SubmitTrackingState::new();
    let order_id = 7106;
    let client_order_id = ClientOrderId::from("O-MODIFY-REJECT");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-MODIFY");
    let strategy_id = StrategyId::from("STRATEGY-MODIFY");
    let account_id = AccountId::from("IB-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
    );
    {
        let mut tracker = state.0.lock().unwrap();
        let order = tracker.active_orders.get_mut(&order_id).unwrap();
        order.accepted = true;
        order.pending_modify = Some(PendingModifyValues {
            total_quantity: Some(1.0),
            limit_price: Some(5000.0),
            aux_price: None,
            trail_stop_price: None,
            command_id: None,
        });
    }

    let notice = Notice {
        request_id: Some(order_id),
        code: 201,
        message: "Order rejected - reason: modify would violate margin".to_string(),
        error_time: None,
        advanced_order_reject_json: String::new(),
    };

    InteractiveBrokersExecutionClient::handle_order_notice(
        &notice,
        &state.0,
        &exec_sender.into(),
        UnixNanos::new(45),
        account_id,
        None,
    )
    .unwrap();

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.account_id, Some(account_id));
            assert_eq!(
                event.reason.as_str(),
                "Order rejected - reason: modify would violate margin"
            );
            assert_eq!(event.ts_event, UnixNanos::new(45));
        }
        event => panic!("Expected modify rejected event, was {event:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());

    let tracker = state.0.lock().unwrap();
    let order = tracker.active_orders.get(&order_id).unwrap();
    assert!(order.accepted);
    assert!(order.pending_modify.is_none());
}

#[rstest]
fn order_notice_for_accepted_order_with_pending_cancel_emits_cancel_rejected() {
    let state = SubmitTrackingState::new();
    let order_id = 7108;
    let client_order_id = ClientOrderId::from("O-CANCEL-REJECT");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-CANCEL");
    let strategy_id = StrategyId::from("STRATEGY-CANCEL");
    let account_id = AccountId::from("IB-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
    );
    {
        let mut tracker = state.0.lock().unwrap();
        let order = tracker.active_orders.get_mut(&order_id).unwrap();
        order.accepted = true;
        order.pending_cancel = true;
        order.perm_id = 9_108;
    }

    let notice = Notice {
        request_id: Some(order_id),
        code: 161,
        message: "Cancel attempted when order is not in a cancellable state".to_string(),
        error_time: None,
        advanced_order_reject_json: String::new(),
    };

    InteractiveBrokersExecutionClient::handle_order_notice(
        &notice,
        &state.0,
        &exec_sender.into(),
        UnixNanos::new(47),
        account_id,
        None,
    )
    .unwrap();

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
            assert_eq!(event.trader_id, trader_id);
            assert_eq!(event.strategy_id, strategy_id);
            assert_eq!(event.instrument_id, instrument_id);
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, Some(VenueOrderId::new("PERM-9108")));
            assert_eq!(event.account_id, Some(account_id));
            assert_eq!(
                event.reason.as_str(),
                "Cancel attempted when order is not in a cancellable state"
            );
            assert_eq!(event.ts_event, UnixNanos::new(47));
        }
        event => panic!("Expected cancel rejected event, was {event:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());

    let tracker = state.0.lock().unwrap();
    let order = tracker.active_orders.get(&order_id).unwrap();
    assert!(order.accepted);
    assert!(!order.pending_cancel);
}

#[rstest]
fn order_notice_for_accepted_order_without_pending_modify_stays_non_terminal() {
    let state = SubmitTrackingState::new();
    let order_id = 7107;
    let client_order_id = ClientOrderId::from("O-ACCEPTED-NOTICE");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-ACCEPTED");
    let strategy_id = StrategyId::from("STRATEGY-ACCEPTED");
    let account_id = AccountId::from("IB-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
    );
    {
        let mut tracker = state.0.lock().unwrap();
        tracker.active_orders.get_mut(&order_id).unwrap().accepted = true;
    }

    for code in [110, 201] {
        let notice = Notice {
            request_id: Some(order_id),
            code,
            message: format!("Venue notice {code}"),
            error_time: None,
            advanced_order_reject_json: String::new(),
        };

        InteractiveBrokersExecutionClient::handle_order_notice(
            &notice,
            &state.0,
            &exec_sender.clone().into(),
            UnixNanos::new(46),
            account_id,
            None,
        )
        .unwrap();
    }

    assert!(exec_receiver.try_recv().is_err());
    state.assert_active(
        order_id,
        client_order_id,
        instrument_id,
        trader_id,
        strategy_id,
        true,
    );
}

#[rstest]
fn resolve_failed_order_list_predecessors_cancels_and_clears_tracking() {
    let state = SubmitTrackingState::new();
    let first_id = 7301;
    let second_id = 7302;
    let first_client_id = ClientOrderId::from("O-PRED-FIRST");
    let second_client_id = ClientOrderId::from("O-PRED-SECOND");
    let strategy_id = StrategyId::from("STRATEGY-PRED-001");
    let account_id = AccountId::from("IB-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();

    let first_order = create_test_limit_order(first_client_id);
    let second_order = create_test_limit_order(second_client_id);
    let mut ib_order_ids = AHashMap::new();
    ib_order_ids.insert(first_client_id, first_id);
    ib_order_ids.insert(second_client_id, second_id);
    for (order, order_id) in [(&first_order, first_id), (&second_order, second_id)] {
        state.cache(
            order_id,
            order.client_order_id(),
            order.instrument_id(),
            order.trader_id(),
            strategy_id,
        );
    }

    InteractiveBrokersExecutionClient::resolve_failed_order_list_predecessors(
        &[first_order, second_order],
        &ib_order_ids,
        &AHashSet::new(),
        &state.0,
        strategy_id,
        account_id,
        &exec_sender.into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        None,
    )
    .unwrap();

    for expected_client_id in [first_client_id, second_client_id] {
        match exec_receiver.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::Canceled(event)) => {
                assert_eq!(event.client_order_id, expected_client_id);
                assert_eq!(event.strategy_id, strategy_id);
                assert_eq!(event.account_id, Some(account_id));
            }
            event => panic!("Expected canceled order event, was {event:?}"),
        }
    }

    assert!(exec_receiver.try_recv().is_err());

    let tracker = state.0.lock().unwrap();
    assert!(tracker.active_orders.is_empty());
    assert!(tracker.order_id_map.is_empty());
    assert!(tracker.venue_order_id_map.is_empty());
}

#[rstest]
fn resolve_failed_order_list_predecessors_skips_failed_cancels() {
    let state = SubmitTrackingState::new();
    let first_id = 7311;
    let second_id = 7312;
    let first_client_id = ClientOrderId::from("O-PRED-PARKED");
    let second_client_id = ClientOrderId::from("O-PRED-CANCELLED");
    let strategy_id = StrategyId::from("STRATEGY-PRED-002");
    let account_id = AccountId::from("IB-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();

    let first_order = create_test_limit_order(first_client_id);
    let second_order = create_test_limit_order(second_client_id);
    let mut ib_order_ids = AHashMap::new();
    ib_order_ids.insert(first_client_id, first_id);
    ib_order_ids.insert(second_client_id, second_id);
    for (order, order_id) in [(&first_order, first_id), (&second_order, second_id)] {
        state.cache(
            order_id,
            order.client_order_id(),
            order.instrument_id(),
            order.trader_id(),
            strategy_id,
        );
    }

    let mut failed_cancels = AHashSet::new();
    failed_cancels.insert(first_client_id);

    InteractiveBrokersExecutionClient::resolve_failed_order_list_predecessors(
        &[first_order, second_order],
        &ib_order_ids,
        &failed_cancels,
        &state.0,
        strategy_id,
        account_id,
        &exec_sender.into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        None,
    )
    .unwrap();

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Canceled(event)) => {
            assert_eq!(event.client_order_id, second_client_id);
        }
        event => panic!("Expected canceled order event, was {event:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());

    let tracker = state.0.lock().unwrap();
    assert!(tracker.active_orders.contains_key(&first_id));
    assert_eq!(tracker.order_id_map.get(&first_client_id), Some(&first_id));
    assert!(!tracker.active_orders.contains_key(&second_id));
}

#[rstest]
fn absent_order_terminal_event_maps_completed_status() {
    let client_order_id = ClientOrderId::from("O-ABSENT");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let tracked = create_tracked_order_context(client_order_id, instrument_id);
    let account_id = AccountId::from("IB-001");
    let ts_init = UnixNanos::new(50);

    let canceled = InteractiveBrokersExecutionClient::absent_order_terminal_event(
        Some((OrderStatusKind::Cancelled, 9_900, 0.0)),
        None,
        &tracked,
        7401,
        account_id,
        ts_init,
    );

    match canceled {
        Some(OrderEventAny::Canceled(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, Some(VenueOrderId::new("PERM-9900")));
            assert_eq!(event.account_id, Some(account_id));
            assert_eq!(event.ts_event, ts_init);
        }
        event => panic!("Expected canceled event, was {event:?}"),
    }

    let rejected = InteractiveBrokersExecutionClient::absent_order_terminal_event(
        Some((OrderStatusKind::Inactive, 0, 0.0)),
        None,
        &tracked,
        7401,
        account_id,
        ts_init,
    );

    match rejected {
        Some(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(
                event.reason.as_str(),
                "IB reports Inactive after a venue notice"
            );
        }
        event => panic!("Expected rejected event, was {event:?}"),
    }

    let filled = InteractiveBrokersExecutionClient::absent_order_terminal_event(
        Some((OrderStatusKind::Filled, 9_900, 1.0)),
        None,
        &tracked,
        7401,
        account_id,
        ts_init,
    );
    assert!(filled.is_none());

    let partially_filled_inactive = InteractiveBrokersExecutionClient::absent_order_terminal_event(
        Some((OrderStatusKind::Inactive, 9_900, 1.0)),
        None,
        &tracked,
        7401,
        account_id,
        ts_init,
    );

    match partially_filled_inactive {
        Some(OrderEventAny::Canceled(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, Some(VenueOrderId::new("PERM-9900")));
            assert_eq!(event.account_id, Some(account_id));
            assert_eq!(event.ts_event, ts_init);
        }
        event => panic!("Expected canceled event, was {event:?}"),
    }

    let unknown = InteractiveBrokersExecutionClient::absent_order_terminal_event(
        None, None, &tracked, 7401, account_id, ts_init,
    );
    assert!(unknown.is_none());

    let filled_before_acceptance = InteractiveBrokersExecutionClient::absent_order_terminal_event(
        Some((OrderStatusKind::Filled, 9_900, 1.0)),
        Some(Ustr::from("Order preset notice")),
        &tracked,
        7401,
        account_id,
        ts_init,
    );
    assert!(filled_before_acceptance.is_none());

    let never_listed = InteractiveBrokersExecutionClient::absent_order_terminal_event(
        None,
        Some(Ustr::from("Price does not conform to the minimum tick")),
        &tracked,
        7401,
        account_id,
        ts_init,
    );

    match never_listed {
        Some(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.account_id, account_id);
            assert_eq!(
                event.reason.as_str(),
                "Price does not conform to the minimum tick"
            );
            assert_eq!(event.ts_event, ts_init);
        }
        event => panic!("Expected rejected event, was {event:?}"),
    }
}

#[rstest]
#[case::unrelated_refresh(2.0, 1.0, None, true)]
#[case::different_limit(2.0, 2.0, Some(100.0), true)]
#[case::acknowledged(2.0, 2.0, Some(101.0), false)]
#[case::rounded_qty(30_999_999.999_999_996, 31_000_000.0, Some(101.0), false)]
#[case::different_fractional_lot(8_388_608.0, 8_388_608.000_000_01, Some(101.0), true)]
#[tokio::test]
async fn open_order_refresh_clears_pending_modify_only_on_match(
    #[case] pending_qty: f64,
    #[case] refresh_qty: f64,
    #[case] refresh_limit: Option<f64>,
    #[case] expect_pending_after: bool,
) {
    let order_id = 7501;
    let client_order_id = ClientOrderId::from("O-PENDING-MODIFY");
    let instrument_id = InstrumentId::from("ETH/USD.PAXOS");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let instrument_provider = create_test_instrument_provider();
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let position_tracker = create_position_tracker();

    let instrument = CurrencyPair::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::from("ETH.USD"))
        .base_currency(Currency::from("ETH"))
        .quote_currency(Currency::USD())
        .price_precision(2)
        .size_precision(8)
        .price_increment(Price::from("0.01"))
        .size_increment(Quantity::from("0.00000001"))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    instrument_provider.insert_test_instrument(InstrumentAny::from(instrument), 12345, 1);
    let modify_command_id = UUID4::new();
    let mut tracked = create_tracked_order_context(client_order_id, instrument_id);
    tracked.accepted = true;
    tracked.pending_modify = Some(PendingModifyValues {
        total_quantity: Some(pending_qty),
        limit_price: Some(101.0),
        aux_price: None,
        trail_stop_price: None,
        command_id: Some(modify_command_id),
    });

    insert_tracked_order(&orders, order_id, tracked);

    let mut open_order = create_test_open_order(order_id, "Submitted", client_order_id.as_str());
    open_order.contract.symbol = IBSymbol::from("ETH");
    open_order.contract.security_type = SecurityType::Crypto;
    open_order.contract.exchange = Exchange::from("PAXOS");
    open_order.order.total_quantity = refresh_qty;
    open_order.order.limit_price = refresh_limit;
    open_order.order.order_type = "LMT".to_string();

    InteractiveBrokersExecutionClient::handle_order_update(
        &OrderUpdate::OpenOrder(open_order),
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await
    .unwrap();

    let mut updated_causation = None;

    while let Ok(event) = exec_receiver.try_recv() {
        if let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = event {
            updated_causation = Some(updated.causation_id);
        }
    }

    let expected_causation = (!expect_pending_after).then_some(modify_command_id);
    assert_eq!(updated_causation, Some(expected_causation));

    let state = orders.lock().unwrap();
    let order = state.active_orders.get(&order_id).unwrap();
    assert_eq!(order.pending_modify.is_some(), expect_pending_after);
}

#[rstest]
fn cancel_all_orders_awaiting_submission_uses_originating_causation_id() {
    let (client, mut rx, cache) = create_test_execution_client();
    let order = add_initialized_zc_order(&cache, "O-AWAITING-CANCEL-ALL", OrderSide::Buy);
    InteractiveBrokersExecutionClient::register_awaiting_submission(
        order.client_order_id(),
        awaiting_submission(&order),
        &client.orders,
    )
    .unwrap();

    let originating_cancel_all_id = UUID4::new();
    let correlation_id = UUID4::new();
    let child_command_id = UUID4::new();

    let cmd = CancelAllOrders::new(
        client.core.trader_id,
        Some(client.core.client_id),
        order.strategy_id(),
        order.instrument_id(),
        None,
        child_command_id,
        UnixNanos::default(),
        None,
        Some(correlation_id),
        Some(originating_cancel_all_id),
    );

    client.cancel_all_orders(cmd).unwrap();

    let canceled = match rx.try_recv().expect("expected OrderCanceled") {
        ExecutionEvent::Order(OrderEventAny::Canceled(event)) => event,
        other => panic!("expected OrderCanceled, was {other:?}"),
    };

    assert_eq!(canceled.client_order_id, order.client_order_id());
    assert_eq!(canceled.causation_id, Some(originating_cancel_all_id));
}

#[tokio::test]
async fn trailing_stop_modify_is_acknowledged_by_its_trail_stop_price() {
    let order_id = 7503;
    let client_order_id = ClientOrderId::from("O-TRAIL-MODIFY");
    let equity = equity_aapl();
    let instrument_id = equity.id();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let instrument_provider = create_test_instrument_provider();
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let position_tracker = create_position_tracker();

    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), 12345, 1);
    let mut tracked = create_tracked_order_context(client_order_id, instrument_id);
    tracked.order_type = OrderType::TrailingStopMarket;
    tracked.accepted = true;
    tracked.last_update = Some((Quantity::from(2), None, Some(Price::from("96.00"))));
    tracked.pending_modify = Some(PendingModifyValues {
        total_quantity: Some(2.0),
        limit_price: None,
        aux_price: Some(1.5),
        trail_stop_price: Some(95.0),
        command_id: None,
    });

    insert_tracked_order(&orders, order_id, tracked);

    let mut open_order = create_test_open_order(order_id, "Submitted", client_order_id.as_str());
    open_order.order.order_type = "TRAIL".to_string();
    open_order.order.total_quantity = 2.0;
    open_order.order.limit_price = None;
    open_order.order.aux_price = Some(1.5);
    open_order.order.trail_stop_price = Some(95.0);

    InteractiveBrokersExecutionClient::handle_order_update(
        &OrderUpdate::OpenOrder(open_order),
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await
    .unwrap();

    let mut updates = Vec::new();

    while let Ok(event) = exec_receiver.try_recv() {
        if let ExecutionEvent::Order(OrderEventAny::Updated(event)) = event {
            updates.push((event.quantity, event.price, event.trigger_price));
        }
    }

    assert_eq!(
        updates,
        vec![(Quantity::from(2), None, Some(Price::from("95.00")))]
    );
    let state = orders.lock().unwrap();
    assert!(state.active_orders[&order_id].pending_modify.is_none());
}

// IB reports limit and trail stop prices on plain stop orders with values that can differ
// between the pre-modify copy and the acknowledgement, so they must not hold the modify open
#[rstest]
#[case::trail_follows_new_trigger(Some(0.0), Some(0.0), Some(99.0))]
#[case::limit_reset_on_ack(Some(101.37), Some(0.0), Some(99.0))]
#[case::trail_keeps_original_trigger(Some(0.0), Some(0.0), Some(100.0))]
#[case::not_reported(None, None, None)]
#[tokio::test]
async fn stop_modify_is_acknowledged_by_its_trigger_alone(
    #[case] pre_modify_limit_price: Option<f64>,
    #[case] reported_limit_price: Option<f64>,
    #[case] reported_trail_stop_price: Option<f64>,
) {
    let order_id = 7504;
    let client_order_id = ClientOrderId::from("O-STOP-MODIFY");
    let equity = equity_aapl();
    let instrument_id = equity.id();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let instrument_provider = create_test_instrument_provider();
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let position_tracker = create_position_tracker();

    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), 12345, 1);
    let mut tracked = create_tracked_order_context(client_order_id, instrument_id);
    tracked.order_type = OrderType::StopMarket;
    tracked.accepted = true;
    tracked.last_update = Some((Quantity::from(1), None, Some(Price::from("100.00"))));
    insert_tracked_order(&orders, order_id, tracked);

    let modify_cmd = |trigger_price: &str| {
        ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("CLIENT-001")),
            StrategyId::from("STRATEGY-001"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from(order_id.to_string())),
            None,
            None,
            Some(Price::from(trigger_price)),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        )
    };

    // IB's copy of the open stop order with the new trigger applied, still carrying the
    // limit and trail stop prices IB reported before the modify
    let outgoing = IBOrder {
        order_type: "STP".to_string(),
        total_quantity: 1.0,
        limit_price: pre_modify_limit_price,
        aux_price: Some(99.0),
        trail_stop_price: Some(100.0),
        ..Default::default()
    };
    InteractiveBrokersExecutionClient::mark_pending_modify(
        &modify_cmd("99.00"),
        order_id,
        &orders,
        &outgoing,
    )
    .unwrap();

    let mut open_order = create_test_open_order(order_id, "PreSubmitted", client_order_id.as_str());
    open_order.order.order_type = "STP".to_string();
    open_order.order.total_quantity = 1.0;
    open_order.order.limit_price = reported_limit_price;
    open_order.order.aux_price = Some(99.0);
    open_order.order.trail_stop_price = reported_trail_stop_price;

    InteractiveBrokersExecutionClient::handle_order_update(
        &OrderUpdate::OpenOrder(open_order),
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await
    .unwrap();

    let mut updates = Vec::new();

    while let Ok(event) = exec_receiver.try_recv() {
        if let ExecutionEvent::Order(OrderEventAny::Updated(event)) = event {
            updates.push(event.trigger_price);
        }
    }

    assert_eq!(updates, vec![Some(Price::from("99.00"))]);
    assert!(
        orders.lock().unwrap().active_orders[&order_id]
            .pending_modify
            .is_none()
    );

    // The next modify of the same order is no longer refused locally
    let next = IBOrder {
        aux_price: Some(98.0),
        trail_stop_price: reported_trail_stop_price,
        ..outgoing
    };
    InteractiveBrokersExecutionClient::mark_pending_modify(
        &modify_cmd("98.00"),
        order_id,
        &orders,
        &next,
    )
    .unwrap();
}

#[rstest]
#[case::tracked(false, vec![Price::from("100.00"), Price::from("101.00")])]
#[case::recovered(true, vec![Price::from("101.00")])]
#[tokio::test]
async fn open_order_refresh_emits_order_updated_only_on_change(
    #[case] recovered: bool,
    #[case] expected_prices: Vec<Price>,
) {
    let order_id = 7502;
    let client_order_id = ClientOrderId::from("O-OPEN-REFRESH");
    let equity = equity_aapl();
    let instrument_id = equity.id();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let instrument_provider = create_test_instrument_provider();
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let position_tracker = create_position_tracker();

    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), 12345, 1);

    if recovered {
        let cached = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .price(Price::from("100.00"))
            .quantity(Quantity::from(2))
            .submit(true)
            .build();
        InteractiveBrokersExecutionClient::cache_recovered_order_tracking(
            order_id, &cached, &orders,
        )
        .unwrap();
    } else {
        let mut tracked = create_tracked_order_context(client_order_id, instrument_id);
        tracked.accepted = true;
        insert_tracked_order(&orders, order_id, tracked);
    }

    let mut updates = Vec::new();

    for limit_price in [100.0, 100.0, 101.0] {
        let mut open_order =
            create_test_open_order(order_id, "PreSubmitted", client_order_id.as_str());
        open_order.order.total_quantity = 2.0;
        open_order.order.limit_price = Some(limit_price);
        open_order.order.order_type = "LMT".to_string();

        InteractiveBrokersExecutionClient::handle_order_update(
            &OrderUpdate::OpenOrder(open_order),
            &orders,
            &instrument_provider,
            &exec_sender.clone().into(),
            nautilus_core::time::get_atomic_clock_realtime(),
            AccountId::from("IB-001"),
            Ustr::from("001"),
            &commission_cache,
            &pending_execution_cache,
            &position_tracker,
            None,
        )
        .await
        .unwrap();

        while let Ok(event) = exec_receiver.try_recv() {
            if let ExecutionEvent::Order(OrderEventAny::Updated(event)) = event {
                updates.push((event.client_order_id, event.quantity, event.price));
            }
        }
    }

    let expected: Vec<_> = expected_prices
        .into_iter()
        .map(|price| (client_order_id, Quantity::from(2), Some(price)))
        .collect();
    assert_eq!(updates, expected);
}

#[rstest]
fn recovered_order_tracking_rejects_route_mapped_to_another_order() {
    let order_id = 7503;
    let instrument_id = equity_aapl().id();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(ClientOrderId::from("O-TRACKED"), instrument_id),
    );
    let recovered = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-RECOVERED"))
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from(2))
        .submit(true)
        .build();

    let result = InteractiveBrokersExecutionClient::cache_recovered_order_tracking(
        order_id, &recovered, &orders,
    );

    assert_eq!(
        result.unwrap_err().to_string(),
        "IB order ID 7503 is already mapped to client order O-TRACKED"
    );
}

#[rstest]
#[case::limit("LMT", Some(Price::from("101.00")), None, Some(101.0), Some(1.5), None)]
#[case::stop("STP", None, Some(Price::from("95.00")), None, Some(95.0), None)]
#[case::trailing("TRAIL", None, Some(Price::from("95.00")), None, Some(2.5), Some(95.0))]
fn modify_changes_only_requested_fields_of_the_open_order(
    #[case] order_type: &str,
    #[case] price: Option<Price>,
    #[case] trigger_price: Option<Price>,
    #[case] expected_limit: Option<f64>,
    #[case] expected_aux: Option<f64>,
    #[case] expected_trail_stop: Option<f64>,
) {
    let equity = equity_aapl();
    let instrument_id = equity.id();
    let instrument_provider = create_test_instrument_provider();
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), 12345, 1);

    let original = IBOrder {
        order_type: order_type.to_string(),
        total_quantity: 1.0,
        limit_price: None,
        aux_price: Some(1.5),
        tif: ibapi::orders::TimeInForce::GoodTillCanceled,
        good_after_time: "20260924 12:31:13 UTC".to_string(),
        oca_group: "PROTECT-1".to_string(),
        oca_type: ibapi::orders::OcaType::ReduceWithBlock,
        outside_rth: true,
        order_ref: "O-RESTORED-1".to_string(),
        account: "DU123".to_string(),
        ..Default::default()
    };

    let params = Params::new(
        [(
            MODIFY_TRAILING_OFFSET_PARAM.to_string(),
            serde_json::json!(2.5),
        )]
        .into(),
    );

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::from("STRATEGY-001"),
        instrument_id,
        ClientOrderId::from("O-RESTORED-1"),
        None,
        Some(Quantity::from(2)),
        price,
        trigger_price,
        UUID4::new(),
        UnixNanos::default(),
        Some(params),
        None,
        None,
    );
    let mut modified = original.clone();

    InteractiveBrokersExecutionClient::apply_modify_fields_to_ib_order(
        &cmd,
        None,
        &mut modified,
        &instrument_provider,
    )
    .unwrap();

    let expected = IBOrder {
        total_quantity: 2.0,
        limit_price: expected_limit,
        aux_price: expected_aux,
        trail_stop_price: expected_trail_stop,
        ..original
    };

    assert_eq!(modified, expected);
}

#[rstest]
#[case::quantity_modify_ignores_moved_trigger(None, Some(94.0), true)]
#[case::requested_trigger_matches(Some(95.0), Some(95.0), true)]
#[case::requested_trigger_differs(Some(95.0), Some(94.0), false)]
#[case::requested_trigger_missing(Some(95.0), None, false)]
fn pending_modify_checks_trailing_trigger_only_when_requested(
    #[case] requested: Option<f64>,
    #[case] reported: Option<f64>,
    #[case] expected: bool,
) {
    let pending = PendingModifyValues {
        total_quantity: Some(2.0),
        limit_price: None,
        aux_price: Some(1.5),
        trail_stop_price: requested,
        command_id: None,
    };

    let order = IBOrder {
        order_type: "TRAIL".to_string(),
        total_quantity: 2.0,
        limit_price: None,
        aux_price: Some(1.5),
        trail_stop_price: reported,
        ..Default::default()
    };

    let size_increment = Quantity::from(1);
    assert_eq!(pending.matches(&order, size_increment), expected);
}

#[rstest]
#[case::rounded_at_boundary(8_388_608.0, 8_388_608.0_f64.next_up(), "1", true)]
#[case::rounded_down(15_200_000.000_000_002, 15_200_000.0, "1", true)]
#[case::rounded_up(30_999_999.999_999_996, 31_000_000.0, "1", true)]
#[case::rounded_fractional(8_388_608.0, 8_388_608.0_f64.next_up(), "0.00000001", true)]
#[case::different_whole_lot(30_999_999.999_999_996, 31_000_001.0, "1", false)]
#[case::different_fractional_lot(8_388_608.0, 8_388_608.000_000_01, "0.00000001", false)]
fn pending_modify_matches_quantity_within_rounding_tolerance(
    #[case] requested: f64,
    #[case] reported: f64,
    #[case] size_increment: &str,
    #[case] expected: bool,
) {
    let pending = PendingModifyValues {
        total_quantity: Some(requested),
        limit_price: None,
        aux_price: None,
        trail_stop_price: None,
        command_id: None,
    };

    let order = IBOrder {
        total_quantity: reported,
        ..Default::default()
    };

    let size_increment = Quantity::from(size_increment);
    assert_eq!(pending.matches(&order, size_increment), expected);
}

#[rstest]
#[case::within_tolerance(100.0, 100.000_000_000_999_9, true)]
#[case::outside_tolerance(100.0, 100.000_000_001_000_1, false)]
#[case::infinite(f64::INFINITY, 100.0, false)]
fn pending_modify_checks_trailing_offset_with_absolute_tolerance(
    #[case] requested: f64,
    #[case] reported: f64,
    #[case] expected: bool,
) {
    let pending = PendingModifyValues {
        total_quantity: None,
        limit_price: None,
        aux_price: Some(requested),
        trail_stop_price: Some(95.0),
        command_id: None,
    };

    let order = IBOrder {
        order_type: "TRAIL".to_string(),
        aux_price: Some(reported),
        trail_stop_price: Some(95.0),
        ..Default::default()
    };

    let size_increment = Quantity::from(1);
    assert_eq!(pending.matches(&order, size_increment), expected);
}

#[rstest]
#[case::stop_trigger("STP", None, (false, false, true), (None, None, Some(1.5), None))]
#[case::stop_quantity("STP", None, (true, false, false), (Some(2.0), None, None, None))]
#[case::limit_price("LMT", None, (false, true, false), (None, Some(101.0), None, None))]
#[case::stop_limit_price_and_trigger(
    "STP LMT",
    None,
    (false, true, true),
    (None, Some(101.0), Some(1.5), None)
)]
#[case::trailing_amount_trigger(
    "TRAIL",
    None,
    (false, false, true),
    (None, None, Some(1.5), Some(95.0))
)]
#[case::trailing_percent_trigger(
    "TRAIL",
    Some(0.5),
    (false, false, true),
    (None, None, None, Some(95.0))
)]
#[case::trailing_limit_trigger(
    "TRAIL LIMIT",
    None,
    (false, false, true),
    (None, None, Some(1.5), Some(95.0))
)]
#[case::trailing_quantity("TRAIL", None, (true, false, false), (Some(2.0), None, None, None))]
fn pending_modify_records_only_requested_fields(
    #[case] order_type: &str,
    #[case] trailing_percent: Option<f64>,
    #[case] requested: (bool, bool, bool),
    #[case] expected: (Option<f64>, Option<f64>, Option<f64>, Option<f64>),
) {
    let (quantity, price, trigger_price) = requested;
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let order_id = 7121;
    let client_order_id = ClientOrderId::from("O-MODIFY-FIELDS");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::from("STRATEGY-001"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from(order_id.to_string())),
        quantity.then(|| Quantity::from(2)),
        price.then(|| Price::from("101.00")),
        trigger_price.then(|| Price::from("95.00")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    // The modified copy with every price field populated, as IB can report on any order type
    let ib_order = IBOrder {
        order_type: order_type.to_string(),
        total_quantity: 2.0,
        limit_price: Some(101.0),
        aux_price: Some(1.5),
        trail_stop_price: Some(95.0),
        trailing_percent,
        ..Default::default()
    };

    InteractiveBrokersExecutionClient::mark_pending_modify(&cmd, order_id, &orders, &ib_order)
        .unwrap();

    let (total_quantity, limit_price, aux_price, trail_stop_price) = expected;
    assert_eq!(
        orders
            .lock()
            .unwrap()
            .order(order_id)
            .unwrap()
            .pending_modify,
        Some(PendingModifyValues {
            total_quantity,
            limit_price,
            aux_price,
            trail_stop_price,
            command_id: Some(cmd.command_id),
        }),
    );
}

#[rstest]
fn pending_modify_is_marked_once_for_matching_tracked_order() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let order_id = 7120;
    let client_order_id = ClientOrderId::from("O-MODIFY-ATOMIC");
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::from("STRATEGY-001"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from(order_id.to_string())),
        Some(Quantity::from(2)),
        Some(Price::from("101.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    let ib_order = IBOrder {
        total_quantity: 2.0,
        limit_price: Some(101.0),
        ..Default::default()
    };

    InteractiveBrokersExecutionClient::mark_pending_modify(&cmd, order_id, &orders, &ib_order)
        .unwrap();

    assert_eq!(
        orders
            .lock()
            .unwrap()
            .order(order_id)
            .unwrap()
            .pending_modify,
        Some(PendingModifyValues {
            total_quantity: Some(2.0),
            limit_price: Some(101.0),
            aux_price: None,
            trail_stop_price: None,
            command_id: Some(cmd.command_id),
        }),
    );
    assert_eq!(
        InteractiveBrokersExecutionClient::mark_pending_modify(&cmd, order_id, &orders, &ib_order,)
            .unwrap_err()
            .to_string(),
        "IB order 7120 already has a pending modify",
    );
}

// Replies to `reqExecutions` reach the update stream with the request's positive ID
#[rstest]
#[case(-1, None)]
#[case(0, None)]
#[case(9001, Some((false, Decimal::ZERO)))]
#[tokio::test]
async fn execution_data_records_own_fill_before_commission_report(
    #[case] request_id: i32,
    #[case] expected_external_change: Option<(bool, Decimal)>,
) {
    let order_id = 7401;
    let client_order_id = ClientOrderId::from("O-OWN-FILL-EAGER");
    let equity = equity_aapl();
    let instrument_id = equity.id();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let instrument_provider = create_test_instrument_provider();
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let position_tracker = create_position_tracker();

    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), 12345, 1);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    let mut exec_data = create_test_execution_data(order_id, "EXEC-EAGER-1", 2.0, 100.0, "BOT");
    exec_data.request_id = request_id;
    let contract_id = exec_data.contract.contract_id;
    InteractiveBrokersExecutionClient::handle_order_update(
        &OrderUpdate::ExecutionData(exec_data),
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await
    .unwrap();

    // No commission yet: the fill is buffered and no event is emitted, but the
    // position stream must already observe the post-fill quantity as its own.
    assert!(exec_receiver.try_recv().is_err());
    assert_eq!(
        check_external_position_change(&position_tracker, contract_id, Decimal::from(2)).await,
        expected_external_change
    );
}

#[rstest]
#[tokio::test]
async fn execution_data_backfills_unset_tracked_perm_id() {
    let order_id = 7402;
    let client_order_id = ClientOrderId::from("O-PERM-BACKFILL");
    let equity = equity_aapl();
    let instrument_id = equity.id();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let instrument_provider = create_test_instrument_provider();
    let (exec_sender, _exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let position_tracker = create_position_tracker();

    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), 12345, 1);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    let mut exec_data = create_test_execution_data(order_id, "EXEC-PERM-1", 2.0, 100.0, "BOT");
    exec_data.execution.perm_id = 8801;
    InteractiveBrokersExecutionClient::handle_order_update(
        &OrderUpdate::ExecutionData(exec_data),
        &orders,
        &instrument_provider,
        &exec_sender.into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await
    .unwrap();

    assert_eq!(
        orders.lock().unwrap().order(order_id).unwrap().perm_id,
        8801
    );
}

#[rstest]
fn list_submit_definitive_partial_failure_preserves_prefix_and_omits_tail() {
    let state = SubmitTrackingState::new();
    let prior_id = 7201;
    let current_id = 7202;
    let tail_id = 7203;
    let prior_client_id = ClientOrderId::from("O-LIST-PRIOR");
    let current_client_id = ClientOrderId::from("O-LIST-NOT-SENT");
    let tail_client_id = ClientOrderId::from("O-LIST-TAIL");
    let prior_instrument_id = InstrumentId::new(Symbol::from("AMD"), Venue::from("SMART"));
    let current_instrument_id = InstrumentId::new(Symbol::from("INTC"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-LIST-001");
    let strategy_id = StrategyId::from("STRATEGY-LIST-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        prior_id,
        prior_client_id,
        prior_instrument_id,
        trader_id,
        strategy_id,
    );
    state.cache(
        current_id,
        current_client_id,
        current_instrument_id,
        trader_id,
        strategy_id,
    );
    assert!(state.emit_accepted(
        prior_id,
        AccountId::from("IB-LIST-001"),
        &exec_sender.clone().into()
    ));
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Accepted(event))
            if event.client_order_id == prior_client_id
                && event.venue_order_id == VenueOrderId::from(prior_id.to_string())
    ));

    let error = ibapi::Error::ServerVersion(170, 169, "order feature".to_string());
    let result = InteractiveBrokersExecutionClient::handle_order_submit_failure(
        &error,
        "Failed to submit order from list",
        current_id,
        AccountId::from("IB-LIST-001"),
        UnixNanos::new(31),
        &state.0,
        &exec_sender.into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        None,
    );

    assert_eq!(
        result.unwrap_err().to_string(),
        format!("Failed to submit order from list: {error}")
    );
    state.assert_active(
        prior_id,
        prior_client_id,
        prior_instrument_id,
        trader_id,
        strategy_id,
        true,
    );
    state.assert_absent(current_id, current_client_id);
    state.assert_absent(tail_id, tail_client_id);

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.client_order_id, current_client_id);
            assert_eq!(event.instrument_id, current_instrument_id);
            assert_eq!(event.ts_event, UnixNanos::new(31));
        }
        event => panic!("Expected rejected order event, was {event:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());
}

#[rstest]
fn list_submit_failure_denies_every_unsubmitted_tail_order() {
    let first_id = ClientOrderId::from("O-LIST-TAIL-001");
    let second_id = ClientOrderId::from("O-LIST-TAIL-002");
    let orders = vec![
        create_test_limit_order(first_id),
        create_test_limit_order(second_id),
    ];
    let strategy_id = StrategyId::from("STRATEGY-LIST-001");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();

    InteractiveBrokersExecutionClient::deny_unsubmitted_order_list(
        &orders,
        DENIAL_ORDER_LIST_SIBLING_SUBMIT_FAILED,
        strategy_id,
        &exec_sender.into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        None,
    )
    .unwrap();

    for expected_id in [first_id, second_id] {
        match exec_receiver.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::Denied(event)) => {
                assert_eq!(event.client_order_id, expected_id);
                assert_eq!(event.strategy_id, strategy_id);
                assert_eq!(event.reason.as_str(), "ORDER_LIST_SIBLING_SUBMIT_FAILED");
            }
            event => panic!("Expected denied order event, was {event:?}"),
        }
    }

    assert!(exec_receiver.try_recv().is_err());
}

#[rstest]
#[case::post_only(
    true,
    false,
    "UNSUPPORTED_POST_ONLY: `post_only` not supported by Interactive Brokers"
)]
#[case::quote_quantity(
    false,
    true,
    "UNSUPPORTED_QUOTE_QUANTITY: Quote quantity requires an inverse instrument"
)]
#[tokio::test]
async fn prepare_order_denies_unsupported_instruction_with_detail(
    #[case] post_only: bool,
    #[case] quote_quantity: bool,
    #[case] expected_reason: &str,
) {
    let (client, mut rx, _cache) = create_test_execution_client();
    *client.next_order_id.lock() = 100;
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(InstrumentId::from("AAPL.XNAS"))
        .client_order_id(ClientOrderId::from("O-UNSUPPORTED-DETAIL"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .price(Price::from("100.00"))
        .post_only(post_only)
        .quote_quantity(quote_quantity)
        .build();
    let cmd = SubmitOrder::from_order(
        &order,
        client.core.trader_id,
        Some(client.core.client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    InteractiveBrokersExecutionClient::register_awaiting_submission(
        order.client_order_id(),
        awaiting_submission(&order),
        &client.orders,
    )
    .unwrap();
    let exec_sender = get_exec_event_sender();
    let result = InteractiveBrokersExecutionClient::prepare_submit_order(
        &cmd,
        async { panic!("denied order must not request a price magnifier") },
        &client.orders,
        &client.next_order_id,
        &client.instrument_provider,
        &exec_sender,
        get_atomic_clock_realtime(),
        client.ib_account,
        &client.order_submit_lock,
    )
    .await;

    assert_eq!(result.err().unwrap().to_string(), expected_reason);

    match next_order_event(&mut rx) {
        OrderEventAny::Denied(event) => {
            assert_eq!(event.client_order_id, order.client_order_id());
            assert_eq!(event.reason.as_str(), expected_reason);
        }
        event => panic!("Expected OrderDenied, was {event:?}"),
    }

    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    assert!(client.orders.lock().unwrap().awaiting_submission.is_empty());
    assert_eq!(*client.next_order_id.lock(), 100);
}

#[rstest]
#[case::single_new_conflict(false, true, true)]
#[case::list_new_conflict(true, true, true)]
#[case::single_legacy_conflict(false, true, false)]
#[case::list_legacy_conflict(true, true, false)]
#[case::single_owned(false, false, true)]
#[case::list_owned(true, false, true)]
#[tokio::test]
async fn prepares_occ_spread_orders_only_under_the_reported_leg_ids(
    #[case] list: bool,
    #[case] conflicting_leg: bool,
    #[case] qualified_by_id: bool,
) {
    let (client, mut rx, _) = create_test_execution_client();
    *client.next_order_id.lock() = 100;
    let long_leg = InstrumentId::from("SPY   270115C00400000.XCBO");
    let short_leg = InstrumentId::from("SPY   270115C00410000.XCBO");

    let owner = if conflicting_leg {
        InstrumentId::new(long_leg.symbol, Venue::from("OPRA"))
    } else {
        long_leg
    };

    let mut option = nautilus_model::instruments::stubs::option_contract_appl();
    option.id = long_leg;
    if qualified_by_id {
        option.info = Some(Params::new(
            [(
                crate::providers::instruments::OCC_LISTING_BY_ID.to_string(),
                serde_json::Value::Bool(true),
            )]
            .into(),
        ));
    }

    client
        .instrument_provider
        .insert_test_instrument(option.into(), 12345, 1);

    let spread_id =
        crate::common::spreads::create_spread_instrument_id(&[(long_leg, 1), (short_leg, -1)])
            .unwrap();
    let contract = create_test_bag_execution_data(100, "exec").contract;
    let mut spread = create_test_option_spread();
    spread.id = spread_id;
    client
        .instrument_provider
        .insert_test_instrument(spread.into(), 0, 1);
    client
        .instrument_provider
        .insert_test_contract(spread_id, contract.clone());
    client
        .instrument_provider
        .insert_test_contract_id_mapping(12345, owner);
    client
        .instrument_provider
        .insert_test_contract_id_mapping(67890, short_leg);

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(spread_id)
        .client_order_id(ClientOrderId::from("O-OCC"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .price(Price::from("5.00"))
        .build();
    InteractiveBrokersExecutionClient::register_awaiting_submission(
        order.client_order_id(),
        awaiting_submission(&order),
        &client.orders,
    )
    .unwrap();
    let exec_sender = get_exec_event_sender();

    let prepared = if list {
        let cmd = SubmitOrderList::new(
            client.core.trader_id,
            Some(client.core.client_id),
            order.strategy_id(),
            OrderList::new(
                OrderListId::from("OL-OCC"),
                spread_id,
                order.strategy_id(),
                vec![order.client_order_id()],
                UnixNanos::default(),
            ),
            vec![OrderInitialized::from(&order)],
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        InteractiveBrokersExecutionClient::prepare_submit_order_list(
            &cmd,
            std::slice::from_ref(&order),
            async { Ok(()) },
            &client.orders,
            &client.next_order_id,
            &client.instrument_provider,
            &exec_sender,
            get_atomic_clock_realtime(),
            client.ib_account,
            order.strategy_id(),
            &client.order_submit_lock,
        )
        .await
        .map(|value| value.unwrap().orders[0].0.clone())
    } else {
        let cmd = SubmitOrder::from_order(
            &order,
            client.core.trader_id,
            Some(client.core.client_id),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        InteractiveBrokersExecutionClient::prepare_submit_order(
            &cmd,
            async { Ok(1) },
            &client.orders,
            &client.next_order_id,
            &client.instrument_provider,
            &exec_sender,
            get_atomic_clock_realtime(),
            client.ib_account,
            &client.order_submit_lock,
        )
        .await
        .map(|value| value.unwrap().contract)
    };

    assert!(client.orders.lock().unwrap().awaiting_submission.is_empty());

    if conflicting_leg && qualified_by_id {
        let prefix = if list {
            "ORDER_LIST_INVALID"
        } else {
            "ORDER_INVALID"
        };

        let detail =
            format!("Cannot submit {spread_id}: IB contract ID 12345 is reported under {owner}");
        let reason = format!("{prefix}: {detail}");

        let expected_error = if list { &detail } else { &reason };
        assert_eq!(prepared.unwrap_err().to_string(), *expected_error);

        let OrderEventAny::Denied(event) = next_order_event(&mut rx) else {
            panic!("expected order denial");
        };

        assert_eq!(event.client_order_id, order.client_order_id());
        assert_eq!(event.instrument_id, spread_id);
        assert_eq!(event.reason.as_str(), reason);
        assert_eq!(client.orders.lock().unwrap().order_id_map.len(), 0);
    } else {
        assert_eq!(prepared.unwrap(), contract);
        assert_eq!(
            client
                .orders
                .lock()
                .unwrap()
                .order_id_map
                .get(&order.client_order_id()),
            Some(&100),
        );
    }

    assert!(rx.try_recv().is_err());
}

#[rstest]
#[case::generic(anyhow::anyhow!("contract not found"), "ORDER_INVALID: contract not found")]
#[case::canonical(anyhow::Error::new(OrderDeniedReason::unsupported_quote_quantity()).context("Failed to transform order"), "UNSUPPORTED_QUOTE_QUANTITY")]
#[case::canonical_detail(anyhow::Error::new(OrderDeniedReason::unsupported_quote_quantity_with_detail("IB error 10244; use base quantity")).context("Failed to transform order"), "UNSUPPORTED_QUOTE_QUANTITY: IB error 10244; use base quantity")]
fn unpreparable_order_is_denied_with_coded_reason(
    #[case] error: anyhow::Error,
    #[case] expected_reason: &str,
) {
    let client_order_id = ClientOrderId::from("O-UNPREPARABLE-001");
    let order = create_test_limit_order(client_order_id);
    let trader_id = TraderId::from("TRADER-001");
    let cmd = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(*IB_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    InteractiveBrokersExecutionClient::register_awaiting_submission(
        client_order_id,
        awaiting_submission(&order),
        &orders,
    )
    .unwrap();

    let result = InteractiveBrokersExecutionClient::deny_unpreparable_order::<()>(
        &cmd,
        &error,
        &orders,
        &exec_sender.into(),
        nautilus_core::time::get_atomic_clock_realtime(),
    );

    assert_eq!(result.unwrap_err().to_string(), expected_reason);

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Denied(event)) => {
            assert_eq!(event.trader_id, trader_id);
            assert_eq!(event.strategy_id, cmd.strategy_id);
            assert_eq!(event.instrument_id, cmd.instrument_id);
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.reason.as_str(), expected_reason);
        }
        event => panic!("Expected denied order event, was {event:?}"),
    }
    assert!(exec_receiver.try_recv().is_err());
    assert!(orders.lock().unwrap().awaiting_submission.is_empty());
}

#[rstest]
#[case::trailing(
    false,
    "ORDER_LIST_INVALID: Failed to transform order: `TrailingOffsetType` Ticks is not supported"
)]
#[case::quote_quantity(
    true,
    "UNSUPPORTED_QUOTE_QUANTITY: Interactive Brokers only accepts a quote quantity (`cash_qty`) for inverse instruments; AAPL.XNAS must use the base quantity"
)]
#[tokio::test]
async fn prepare_order_list_fails_before_submission_on_an_untransformable_child(
    #[case] quote_quantity: bool,
    #[case] expected_reason: &str,
) {
    let equity = equity_aapl();
    let instrument_id = equity.id();
    let instrument_provider = create_test_instrument_provider();
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), 12345, 1);
    let entry = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-LIST-ENTRY"))
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from(1))
        .build();

    let stop = OrderTestBuilder::new(if quote_quantity {
        OrderType::StopMarket
    } else {
        OrderType::TrailingStopMarket
    })
    .instrument_id(instrument_id)
    .client_order_id(ClientOrderId::from("O-LIST-STOP"))
    .parent_order_id(entry.client_order_id())
    .quote_quantity(quote_quantity)
    .side(OrderSide::Sell)
    .quantity(Quantity::from(1))
    .trigger_price(Price::from("95.00"))
    .trailing_offset(Decimal::from(5))
    .trailing_offset_type(TrailingOffsetType::Ticks)
    .build();

    let orders = vec![entry.clone(), stop.clone()];

    let cmd = SubmitOrderList::new(
        TraderId::from("TRADER-001"),
        Some(*IB_CLIENT_ID),
        entry.strategy_id(),
        OrderList::new(
            OrderListId::from("OL-IB-UNTRANSFORMABLE"),
            instrument_id,
            entry.strategy_id(),
            vec![entry.client_order_id(), stop.client_order_id()],
            UnixNanos::default(),
        ),
        vec![
            OrderInitialized::from(&entry),
            OrderInitialized::from(&stop),
        ],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let tracker = OrderTracker::new(NATIVE_CLIENT_ID);

    for order in &orders {
        InteractiveBrokersExecutionClient::register_awaiting_submission(
            order.client_order_id(),
            awaiting_submission(order),
            &tracker,
        )
        .unwrap();
    }

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let submit_lock = Arc::new(tokio::sync::Mutex::new(()));
    let result = InteractiveBrokersExecutionClient::prepare_submit_order_list(
        &cmd,
        &orders,
        async { Ok(()) },
        &tracker,
        &Arc::new(Mutex::new(7401)),
        &instrument_provider,
        &sender.clone().into(),
        get_atomic_clock_realtime(),
        Ustr::from("DU001"),
        entry.strategy_id(),
        &submit_lock,
    )
    .await;

    assert!(result.is_err());

    for order in &orders {
        let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = receiver.try_recv().unwrap()
        else {
            panic!("Expected order denial");
        };

        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.instrument_id, order.instrument_id());
        assert_eq!(denied.strategy_id, order.strategy_id());
        assert_eq!(denied.reason.as_str(), expected_reason);
    }

    assert_eq!(
        receiver.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    assert!(tracker.lock().unwrap().awaiting_submission.is_empty());
}

#[rstest]
fn prepare_order_list_fails_before_submission_on_a_child_tagged_with_the_other_side() {
    let equity = equity_aapl();
    let instrument_id = equity.id();
    let instrument_provider = create_test_instrument_provider();
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), 12345, 1);
    let entry = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-LIST-ENTRY"))
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from(1))
        .build();
    // Tracking would expect SLD executions for this child while IB fills a BUY
    let stop = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-LIST-STOP"))
        .parent_order_id(entry.client_order_id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(1))
        .trigger_price(Price::from("95.00"))
        .tags(vec![Ustr::from(r#"IBOrderTags:{"action":"BUY"}"#)])
        .build();
    let orders = vec![entry.clone(), stop.clone()];

    let cmd = SubmitOrderList::new(
        TraderId::from("TRADER-001"),
        Some(*IB_CLIENT_ID),
        entry.strategy_id(),
        OrderList::new(
            OrderListId::from("OL-IB-SIDE-CONFLICT"),
            instrument_id,
            entry.strategy_id(),
            vec![entry.client_order_id(), stop.client_order_id()],
            UnixNanos::default(),
        ),
        vec![
            OrderInitialized::from(&entry),
            OrderInitialized::from(&stop),
        ],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let ib_order_ids = AHashMap::from([
        (entry.client_order_id(), 7411),
        (stop.client_order_id(), 7412),
    ]);

    let error = InteractiveBrokersExecutionClient::prepare_order_list(
        &cmd,
        &orders,
        &ib_order_ids,
        &OrderTracker::new(NATIVE_CLIENT_ID),
        &instrument_provider,
        Ustr::from("DU001"),
    )
    .expect_err("a child whose IB action conflicts with its side fails preparation");

    assert_eq!(
        format!("{error:#}"),
        "Failed to transform order: IBOrderTags action BUY conflicts with the SELL order side"
    );
}

#[tokio::test]
async fn list_submit_ambiguous_partial_failure_retains_attempted_children_only() {
    let state = SubmitTrackingState::new();
    let prior_id = 7301;
    let current_id = 7302;
    let tail_id = 7303;
    let prior_client_id = ClientOrderId::from("O-LIST-AMBIGUOUS-PRIOR");
    let current_client_id = ClientOrderId::from("O-LIST-AMBIGUOUS-CURRENT");
    let tail_client_id = ClientOrderId::from("O-LIST-AMBIGUOUS-TAIL");
    let prior_instrument_id = InstrumentId::new(Symbol::from("META"), Venue::from("SMART"));
    let current_instrument_id = InstrumentId::new(Symbol::from("GOOG"), Venue::from("SMART"));
    let trader_id = TraderId::from("TRADER-LIST-002");
    let strategy_id = StrategyId::from("STRATEGY-LIST-002");
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    state.cache(
        prior_id,
        prior_client_id,
        prior_instrument_id,
        trader_id,
        strategy_id,
    );
    state.cache(
        current_id,
        current_client_id,
        current_instrument_id,
        trader_id,
        strategy_id,
    );
    assert!(state.emit_accepted(
        prior_id,
        AccountId::from("IB-001"),
        &exec_sender.clone().into()
    ));
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Accepted(event))
            if event.client_order_id == prior_client_id
                && event.venue_order_id == VenueOrderId::from(prior_id.to_string())
    ));

    let result = InteractiveBrokersExecutionClient::handle_order_submit_failure(
        &ibapi::Error::Io(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "socket closed after partial write",
        )),
        "Failed to submit order from list",
        current_id,
        AccountId::from("IB-001"),
        UnixNanos::new(37),
        &state.0,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        None,
    );

    assert_eq!(
        result.unwrap_err().to_string(),
        "Failed to submit order from list; outcome is unknown after possible transmission: socket closed after partial write"
    );
    assert!(exec_receiver.try_recv().is_err());
    state.assert_active(
        prior_id,
        prior_client_id,
        prior_instrument_id,
        trader_id,
        strategy_id,
        true,
    );
    state.assert_active(
        current_id,
        current_client_id,
        current_instrument_id,
        trader_id,
        strategy_id,
        false,
    );
    state.assert_absent(tail_id, tail_client_id);

    process_submitted_status(current_id, &state, &exec_sender.clone().into()).await;

    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Accepted(event))
            if event.client_order_id == current_client_id
                && event.venue_order_id == VenueOrderId::from(current_id.to_string())
    ));
    assert!(exec_receiver.try_recv().is_err());
    state.assert_active(
        prior_id,
        prior_client_id,
        prior_instrument_id,
        trader_id,
        strategy_id,
        true,
    );
    state.assert_active(
        current_id,
        current_client_id,
        current_instrument_id,
        trader_id,
        strategy_id,
        true,
    );
    state.assert_absent(tail_id, tail_client_id);
}

#[rstest]
#[case::price(OrderType::TrailingStopMarket, Some(TrailingOffsetType::Price), None)]
#[case::basis_points(
    OrderType::TrailingStopLimit,
    Some(TrailingOffsetType::BasisPoints),
    None
)]
#[case::unset(OrderType::TrailingStopMarket, None, None)]
#[case::not_trailing(OrderType::Limit, Some(TrailingOffsetType::Ticks), None)]
#[case::ticks(
    OrderType::TrailingStopMarket,
    Some(TrailingOffsetType::Ticks),
    Some(
        "UNSUPPORTED_TRAILING_OFFSET_TYPE: `TrailingOffsetType` Ticks is not supported (only PRICE and BASIS_POINTS are supported)"
    )
)]
fn unsupported_trailing_offset_reason_allows_price_and_basis_points(
    #[case] order_type: OrderType,
    #[case] trailing_offset_type: Option<TrailingOffsetType>,
    #[case] expected: Option<&str>,
) {
    let reason = InteractiveBrokersExecutionClient::unsupported_trailing_offset_reason(
        order_type,
        trailing_offset_type,
    );

    assert_eq!(reason.as_deref(), expected);
}

#[rstest]
fn submit_order_denies_reduce_only() {
    let (client, mut rx, cache) = create_test_execution_client();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(create_test_stock_instrument())
        .client_order_id(ClientOrderId::from("O-IB-REDUCE-ONLY"))
        .side(OrderSide::Sell)
        .price(Price::from("100.00"))
        .quantity(Quantity::from(1))
        .reduce_only(true)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*IB_CLIENT_ID), false)
        .unwrap();
    let cmd = SubmitOrder::from_order(
        &order,
        client.core.trader_id,
        Some(client.core.client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    client.submit_order(cmd).unwrap();

    match next_order_event(&mut rx) {
        OrderEventAny::Denied(event) => {
            assert_eq!(event.client_order_id, order.client_order_id());
            assert_eq!(event.reason, "UNSUPPORTED_REDUCE_ONLY");
        }
        event => panic!("Expected OrderDenied, was {event:?}"),
    }

    assert!(rx.try_recv().is_err());
}

#[rstest]
fn submit_order_denies_when_client_not_ready() {
    let (client, mut rx, cache) = create_test_execution_client();
    let order = create_test_limit_order(ClientOrderId::from("O-IB-001"));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*IB_CLIENT_ID), false)
        .unwrap();
    let cmd = SubmitOrder::from_order(
        &order,
        client.core.trader_id,
        Some(client.core.client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    client.submit_order(cmd).unwrap();

    match next_order_event(&mut rx) {
        OrderEventAny::Denied(event) => {
            assert_eq!(event.client_order_id, order.client_order_id());
            assert_eq!(
                event.reason.to_string(),
                "IB_CLIENT_NOT_READY: Interactive Brokers client is not ready; refusing to submit order"
            );
        }
        event => panic!("Expected OrderDenied, was {event:?}"),
    }
}

#[rstest]
fn submit_order_list_denies_all_orders_when_reduce_only_is_present() {
    let (client, mut rx, cache) = create_test_execution_client();
    let reduce_only = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(create_test_stock_instrument())
        .client_order_id(ClientOrderId::from("O-IB-REDUCE-ONLY"))
        .side(OrderSide::Sell)
        .price(Price::from("100.00"))
        .quantity(Quantity::from(1))
        .reduce_only(true)
        .submit(true)
        .build();
    let regular = create_test_limit_order(ClientOrderId::from("O-IB-REGULAR"));
    for order in [&reduce_only, &regular] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*IB_CLIENT_ID), false)
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::from("OL-IB-REDUCE-ONLY"),
        reduce_only.instrument_id(),
        reduce_only.strategy_id(),
        vec![reduce_only.client_order_id(), regular.client_order_id()],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        client.core.trader_id,
        Some(client.core.client_id),
        reduce_only.strategy_id(),
        order_list,
        vec![
            OrderInitialized::from(&reduce_only),
            OrderInitialized::from(&regular),
        ],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.submit_order_list(cmd).unwrap();

    for client_order_id in [reduce_only.client_order_id(), regular.client_order_id()] {
        match next_order_event(&mut rx) {
            OrderEventAny::Denied(event) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.reason, "UNSUPPORTED_REDUCE_ONLY");
            }
            event => panic!("Expected OrderDenied, was {event:?}"),
        }
    }

    assert!(rx.try_recv().is_err());
}

#[rstest]
fn submit_order_list_denies_all_orders_when_client_not_ready() {
    let (client, mut rx, cache) = create_test_execution_client();
    let order1 = create_test_limit_order(ClientOrderId::from("O-IB-001"));
    let order2 = create_test_limit_order(ClientOrderId::from("O-IB-002"));
    for order in [&order1, &order2] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*IB_CLIENT_ID), false)
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::from("OL-IB-001"),
        order1.instrument_id(),
        order1.strategy_id(),
        vec![order1.client_order_id(), order2.client_order_id()],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        client.core.trader_id,
        Some(client.core.client_id),
        order1.strategy_id(),
        order_list,
        vec![
            OrderInitialized::from(&order1),
            OrderInitialized::from(&order2),
        ],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.submit_order_list(cmd).unwrap();

    for expected_client_order_id in [order1.client_order_id(), order2.client_order_id()] {
        match next_order_event(&mut rx) {
            OrderEventAny::Denied(event) => {
                assert_eq!(event.client_order_id, expected_client_order_id);
                assert_eq!(
                    event.reason.to_string(),
                    "IB_CLIENT_NOT_READY: Interactive Brokers client is not ready; refusing to submit order list"
                );
            }
            event => panic!("Expected OrderDenied, was {event:?}"),
        }
    }
}

#[rstest]
fn modify_order_denies_when_client_not_ready() {
    let (client, mut rx, _) = create_test_execution_client();
    let order = create_test_limit_order(ClientOrderId::from("O-IB-001"));

    let cmd = ModifyOrder::new(
        client.core.trader_id,
        Some(client.core.client_id),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(VenueOrderId::from("1001")),
        Some(Quantity::from(2)),
        Some(Price::from("101.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    let cause = cmd.command_id;
    client.modify_order(cmd).unwrap();

    match next_order_event(&mut rx) {
        OrderEventAny::ModifyDenied(event) => {
            assert_eq!(event.trader_id, client.core.trader_id);
            assert_eq!(event.client_order_id, order.client_order_id());
            assert_eq!(event.instrument_id, order.instrument_id());
            assert_eq!(event.strategy_id, order.strategy_id());
            assert_eq!(event.venue_order_id, Some(VenueOrderId::from("1001")));
            assert_eq!(event.account_id, Some(client.core.account_id));
            assert_eq!(event.ts_init, event.ts_event);
            assert_eq!(event.causation_id, Some(cause));
            assert_eq!(
                event.reason.to_string(),
                "Interactive Brokers client is not ready; refusing to modify order"
            );
        }
        event => panic!("Expected OrderModifyDenied, was {event:?}"),
    }

    assert!(rx.try_recv().is_err());
}

#[rstest]
#[case::quantity_change(Some(Quantity::from(100)), Some(40))]
#[case::price_change(None, None)]
fn modify_display_size_reads_cached_order_for_quantity_changes(
    #[case] quantity: Option<Quantity>,
    #[case] expected: Option<i32>,
) {
    let (client, _rx, cache) = create_test_execution_client();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(create_test_stock_instrument())
        .price(Price::from("100.00"))
        .quantity(Quantity::from(40))
        .display_qty(Quantity::from(40))
        .build();

    let cmd = ModifyOrder::new(
        client.core.trader_id,
        Some(client.core.client_id),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        None,
        quantity,
        Some(Price::from("101.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    assert_eq!(client.modify_display_size(&cmd).unwrap(), expected);
}

#[rstest]
fn cancel_order_denies_when_client_not_ready() {
    let (client, mut rx, cache) = create_test_execution_client();
    let order = create_test_limit_order(ClientOrderId::from("O-IB-001"));
    let accepted = OrderEventAny::Accepted(OrderAccepted::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::from("1001"),
        client.core.account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
    ));
    {
        let mut cache = cache.borrow_mut();
        cache
            .add_order(order.clone(), None, Some(client.core.client_id), false)
            .unwrap();
        cache.update_order(&accepted).unwrap();
    }

    let cmd = CancelOrder::new(
        client.core.trader_id,
        Some(client.core.client_id),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(VenueOrderId::from("1001")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    let cause = cmd.command_id;
    client.cancel_order(cmd).unwrap();

    match next_order_event(&mut rx) {
        OrderEventAny::CancelDenied(event) => {
            assert_eq!(event.trader_id, order.trader_id());
            assert_eq!(event.client_order_id, order.client_order_id());
            assert_eq!(event.instrument_id, order.instrument_id());
            assert_eq!(event.strategy_id, order.strategy_id());
            assert_eq!(event.venue_order_id, Some(VenueOrderId::from("1001")));
            assert_eq!(event.account_id, Some(client.core.account_id));
            assert_eq!(event.ts_init, event.ts_event);
            assert_eq!(event.causation_id, Some(cause));
            assert_eq!(
                event.reason.to_string(),
                "Interactive Brokers client is not ready; refusing to cancel order"
            );
        }
        event => panic!("Expected OrderCancelDenied, was {event:?}"),
    }

    assert!(rx.try_recv().is_err());
}

#[rstest]
fn cancel_order_denies_unknown_order_without_caching_it() {
    let (client, mut rx, cache) = create_test_execution_client();
    let client_order_id = ClientOrderId::from("O-IB-UNKNOWN-CANCEL");
    let cause = UUID4::new();
    let strategy_id = StrategyId::from("S-UNKNOWN");
    let instrument_id = InstrumentId::from("AAPL.NASDAQ");
    let venue_order_id = VenueOrderId::from("9012");

    let command = CancelOrder::new(
        client.core.trader_id,
        Some(client.core.client_id),
        strategy_id,
        instrument_id,
        client_order_id,
        Some(venue_order_id),
        cause,
        UnixNanos::from(17),
        None,
        None,
        None,
    );
    client.cancel_order(command).unwrap();

    let OrderEventAny::CancelDenied(event) = next_order_event(&mut rx) else {
        panic!("expected cancel denial")
    };

    assert_eq!(event.trader_id, client.core.trader_id);
    assert_eq!(event.strategy_id, strategy_id);
    assert_eq!(event.instrument_id, instrument_id);
    assert_eq!(event.client_order_id, client_order_id);
    assert_eq!(event.venue_order_id, Some(venue_order_id));
    assert_eq!(event.account_id, Some(client.core.account_id));
    assert_eq!(event.causation_id, Some(cause));
    assert_eq!(event.ts_event, event.ts_init);
    assert!(cache.borrow().order(&client_order_id).is_none());
    assert!(rx.try_recv().is_err());
}

#[rstest]
fn cancel_all_orders_emits_no_events_when_client_not_ready() {
    let (client, mut rx, cache) = create_test_execution_client();
    let order = create_test_limit_order(ClientOrderId::from("O-IB-001"));
    let accepted = OrderEventAny::Accepted(OrderAccepted::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::from("1001"),
        client.core.account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
    ));
    {
        let mut cache = cache.borrow_mut();
        cache
            .add_order(order.clone(), None, Some(client.core.client_id), false)
            .unwrap();
        cache.update_order(&accepted).unwrap();
    }

    let cmd = CancelAllOrders::new(
        client.core.trader_id,
        Some(client.core.client_id),
        order.strategy_id(),
        order.instrument_id(),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.cancel_all_orders(cmd).unwrap();

    // A whole-request local failure must not become one rejection per order
    assert!(rx.try_recv().is_err(), "expected no events");
}

fn add_accepted_cache_order(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: &str,
    instrument_id: InstrumentId,
    side: OrderSide,
    strategy_id: &str,
    venue_order_id: &str,
    account_id: AccountId,
) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from(client_order_id))
        .strategy_id(StrategyId::from(strategy_id))
        .side(side)
        .price(Price::from("100.00"))
        .quantity(Quantity::from(1))
        .submit(true)
        .build();
    let accepted = OrderEventAny::Accepted(OrderAccepted::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::from(venue_order_id),
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
    ));
    let mut cache = cache.borrow_mut();
    cache
        .add_order(order, None, Some(*IB_CLIENT_ID), false)
        .unwrap();
    cache.update_order(&accepted).unwrap();
}

#[rstest]
#[case::same_owner(false, false)]
#[case::accepted_changed_owner(true, false)]
#[case::submitted_changed_owner(true, true)]
fn test_startup_validates_occ_listings_for_working_spreads(
    #[case] changed_owner: bool,
    #[case] submitted: bool,
) {
    let (client, _, cache) = create_test_execution_client();
    let mut alias = nautilus_model::instruments::stubs::option_contract_appl();
    alias.id = InstrumentId::from("AAPL  270115C00150000.XCBO");
    alias.info = Some(Params::new(
        [(
            crate::providers::instruments::OCC_LISTING_BY_ID.to_string(),
            serde_json::Value::Bool(true),
        )]
        .into(),
    ));
    let alias_id = alias.id;
    let owner_id = InstrumentId::new(alias_id.symbol, Venue::from("OPRA"));
    let short_leg = InstrumentId::from("AAPL  270115C00155000.XCBO");
    let spread_id =
        crate::common::spreads::create_spread_instrument_id(&[(alias_id, 1), (short_leg, -1)])
            .unwrap();
    client
        .instrument_provider
        .insert_test_instrument(alias.into(), 1001, 1);

    if changed_owner {
        client
            .instrument_provider
            .insert_test_contract_id_mapping(1001, owner_id);
    }

    if submitted {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(spread_id)
            .client_order_id(ClientOrderId::from("O-WORKING-SPREAD"))
            .side(OrderSide::Buy)
            .price(Price::from("100.00"))
            .quantity(Quantity::from(1))
            .build();
        let submitted = OrderEventAny::Submitted(OrderSubmitted::new(
            order.trader_id(),
            order.strategy_id(),
            spread_id,
            order.client_order_id(),
            client.core.account_id,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ));
        let mut cache = cache.borrow_mut();
        cache
            .add_order(order, None, Some(*IB_CLIENT_ID), false)
            .unwrap();
        cache.update_order(&submitted).unwrap();
    } else {
        add_accepted_cache_order(
            &cache,
            "O-WORKING-SPREAD",
            spread_id,
            OrderSide::Buy,
            "S-001",
            "101",
            client.core.account_id,
        );
    }

    let outcome = client.validate_cached_occ_listings();

    if changed_owner {
        assert_eq!(
            outcome.unwrap_err().to_string(),
            format!(
                "Cannot reconcile cached IB exposure for {alias_id}: contract ID 1001 is reported under {owner_id}"
            ),
        );
    } else {
        outcome.unwrap();
    }
}

fn insert_side_tracked_order(
    client: &InteractiveBrokersExecutionClient,
    order_id: i32,
    client_order_id: &str,
    instrument_id: InstrumentId,
    side: OrderSide,
    strategy_id: &str,
    perm_id: i64,
) {
    let mut order =
        create_tracked_order_context(ClientOrderId::from(client_order_id), instrument_id);
    order.order_side = side;
    order.strategy_id = StrategyId::from(strategy_id);
    order.accepted = true;
    order.perm_id = perm_id;
    insert_tracked_order(&client.orders, order_id, order);
}

fn record_side_group(
    client: &InteractiveBrokersExecutionClient,
    client_order_id: &str,
    order_id: i32,
    perm_id: i64,
    side: OrderSide,
    account_id: AccountId,
) {
    let mut parent = create_tracked_order_context(
        ClientOrderId::from(client_order_id),
        create_test_stock_instrument(),
    );
    parent.order_side = side;
    parent.perm_id = perm_id;
    let mut sibling = create_test_open_order(order_id + 1, "Submitted", client_order_id);
    sibling.order.perm_id = perm_id + 1;
    client.orders.lock().unwrap().record_incarnation(
        order_id,
        &parent,
        account_id,
        perm_id + 1,
        Some(&sibling),
        false,
    );
}

#[rstest]
#[case::unsided(
    None,
    vec![
        ("O-CACHE-BUY", Some("1001")),
        ("O-CACHE-SELL", Some("1002")),
        ("O-GROUP-SELL", None),
        ("O-TRACK-BUY", Some("21")),
        ("O-TRACK-SELL", Some("PERM-222")),
    ],
)]
#[case::buy(
    Some(OrderSide::Buy),
    vec![("O-CACHE-BUY", Some("1001")), ("O-TRACK-BUY", Some("21"))],
)]
#[case::sell(
    Some(OrderSide::Sell),
    vec![
        ("O-CACHE-SELL", Some("1002")),
        ("O-GROUP-SELL", None),
        ("O-TRACK-SELL", Some("PERM-222")),
    ],
)]
fn cancel_all_targets_select_requested_side_across_sources(
    #[case] order_side: Option<OrderSide>,
    #[case] expected: Vec<(&str, Option<&str>)>,
) {
    let (client, _rx, cache) = create_test_execution_client();
    let account_id = client.core.account_id;
    let aapl = create_test_stock_instrument();
    let msft = InstrumentId::from("MSFT.SMART");
    add_accepted_cache_order(
        &cache,
        "O-CACHE-BUY",
        aapl,
        OrderSide::Buy,
        "S-001",
        "1001",
        account_id,
    );
    add_accepted_cache_order(
        &cache,
        "O-CACHE-SELL",
        aapl,
        OrderSide::Sell,
        "S-002",
        "1002",
        account_id,
    );
    add_accepted_cache_order(
        &cache,
        "O-CACHE-MSFT",
        msft,
        OrderSide::Sell,
        "S-002",
        "1003",
        account_id,
    );
    add_accepted_cache_order(
        &cache,
        "O-CACHE-OTHER-ACCOUNT",
        aapl,
        OrderSide::Sell,
        "S-002",
        "1004",
        AccountId::from("IB-002"),
    );
    // Tracked but not cached: the tracker is the fallback selection path
    insert_side_tracked_order(&client, 11, "O-CACHE-BUY", aapl, OrderSide::Buy, "S-001", 0);
    insert_side_tracked_order(&client, 21, "O-TRACK-BUY", aapl, OrderSide::Buy, "S-003", 0);
    insert_side_tracked_order(
        &client,
        22,
        "O-TRACK-SELL",
        aapl,
        OrderSide::Sell,
        "S-004",
        222,
    );
    insert_side_tracked_order(
        &client,
        23,
        "O-TRACK-MSFT",
        msft,
        OrderSide::Buy,
        "S-003",
        0,
    );
    record_side_group(
        &client,
        "O-GROUP-SELL",
        31,
        301,
        OrderSide::Sell,
        account_id,
    );
    record_side_group(
        &client,
        "O-GROUP-OTHER-ACCOUNT",
        41,
        401,
        OrderSide::Sell,
        AccountId::from("IB-002"),
    );

    let cmd = CancelAllOrders::new(
        client.core.trader_id,
        Some(client.core.client_id),
        StrategyId::from("S-001"),
        aapl,
        order_side,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    let targets = client.cancel_all_targets(&cmd).unwrap();

    let expected: Vec<_> = expected
        .into_iter()
        .map(|(id, venue_id)| (ClientOrderId::from(id), venue_id.map(VenueOrderId::from)))
        .collect();
    assert_eq!(targets, expected);
}

#[rstest]
fn cancel_all_targets_sided_request_without_matches_selects_nothing() {
    let (client, _rx, cache) = create_test_execution_client();
    let account_id = client.core.account_id;
    let aapl = create_test_stock_instrument();
    add_accepted_cache_order(
        &cache,
        "O-CACHE-BUY",
        aapl,
        OrderSide::Buy,
        "S-001",
        "1001",
        account_id,
    );
    insert_side_tracked_order(&client, 21, "O-TRACK-BUY", aapl, OrderSide::Buy, "S-002", 0);
    record_side_group(&client, "O-GROUP-BUY", 31, 301, OrderSide::Buy, account_id);

    let cmd = CancelAllOrders::new(
        client.core.trader_id,
        Some(client.core.client_id),
        StrategyId::from("S-001"),
        aapl,
        Some(OrderSide::Sell),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    let targets = client.cancel_all_targets(&cmd).unwrap();

    assert_eq!(targets, vec![]);
}

fn create_test_execution_data(
    order_id: i32,
    execution_id: &str,
    shares: f64,
    price: f64,
    side: &str,
) -> ExecutionData {
    let contract = Contract {
        contract_id: 12345,
        symbol: IBSymbol::from("SPY"),
        security_type: SecurityType::Option,
        last_trade_date_or_contract_month: String::from("20250101"),
        strike: 400.0,
        right: Some(OptionRight::Call),
        multiplier: String::from("100"),
        exchange: Exchange::from("SMART"),
        currency: IBCurrency::from("USD"),
        local_symbol: String::from("SPY C400"),
        trading_class: String::new(),
        combo_legs: vec![],
        ..Default::default()
    };

    let execution = Execution {
        execution_id: execution_id.to_string(),
        order_id,
        time: String::from("20250101 08:00:00"),
        side: if side == "BOT" {
            ExecutionSide::Bought
        } else {
            ExecutionSide::Sold
        },
        shares,
        price,
        perm_id: 0,
        client_id: NATIVE_CLIENT_ID,
        liquidation: 0,
        account_number: String::from("001"),
        exchange: String::new(),
        cumulative_quantity: shares,
        average_price: price,
        order_reference: String::new(),
        ev_rule: String::new(),
        ev_multiplier: None,
        model_code: String::new(),
        last_liquidity: Liquidity::None,
        pending_price_revision: false,
        submitter: String::new(),
    };

    ExecutionData {
        request_id: 0,
        contract,
        execution,
    }
}

fn create_test_stock_execution_data(
    contract_id: i32,
    order_id: i32,
    execution_id: &str,
) -> ExecutionData {
    let contract = Contract {
        contract_id,
        symbol: IBSymbol::from("AAPL"),
        security_type: SecurityType::Stock,
        exchange: Exchange::from("SMART"),
        currency: IBCurrency::from("USD"),
        ..Default::default()
    };

    let execution = Execution {
        execution_id: execution_id.to_string(),
        order_id,
        time: String::from("20250101 08:00:00"),
        side: ExecutionSide::Bought,
        shares: 10.0,
        price: 150.25,
        perm_id: 0,
        client_id: NATIVE_CLIENT_ID,
        liquidation: 0,
        account_number: String::from("001"),
        exchange: String::new(),
        cumulative_quantity: 10.0,
        average_price: 150.25,
        order_reference: String::from("O-IB-001"),
        ev_rule: String::new(),
        ev_multiplier: None,
        model_code: String::new(),
        last_liquidity: Liquidity::None,
        pending_price_revision: false,
        submitter: String::new(),
    };

    ExecutionData {
        request_id: 0,
        contract,
        execution,
    }
}

fn create_test_bag_execution_data(order_id: i32, execution_id: &str) -> ExecutionData {
    let contract = Contract {
        symbol: IBSymbol::from("SPY"),
        security_type: SecurityType::Spread,
        exchange: Exchange::from("SMART"),
        currency: IBCurrency::from("USD"),
        combo_legs: vec![
            ibapi::contracts::ComboLeg {
                contract_id: 12345,
                ratio: 1,
                action: LegAction::Buy,
                exchange: String::from("SMART"),
                open_close: ibapi::contracts::ComboLegOpenClose::Same,
                short_sale_slot: 0,
                designated_location: String::new(),
                exempt_code: 0,
            },
            ibapi::contracts::ComboLeg {
                contract_id: 67890,
                ratio: 1,
                action: LegAction::Sell,
                exchange: String::from("SMART"),
                open_close: ibapi::contracts::ComboLegOpenClose::Same,
                short_sale_slot: 0,
                designated_location: String::new(),
                exempt_code: 0,
            },
        ],
        ..Default::default()
    };

    let execution = Execution {
        execution_id: execution_id.to_string(),
        order_id,
        time: String::from("20250101 08:00:00"),
        side: ExecutionSide::Bought,
        shares: 1.0,
        price: 1.25,
        perm_id: 0,
        client_id: NATIVE_CLIENT_ID,
        liquidation: 0,
        account_number: String::from("001"),
        exchange: String::new(),
        cumulative_quantity: 1.0,
        average_price: 1.25,
        order_reference: String::from("O-IB-SPREAD"),
        ev_rule: String::new(),
        ev_multiplier: None,
        model_code: String::new(),
        last_liquidity: Liquidity::None,
        pending_price_revision: false,
        submitter: String::new(),
    };

    ExecutionData {
        request_id: 0,
        contract,
        execution,
    }
}

fn create_test_option_spread() -> OptionSpread {
    OptionSpread::builder()
        .instrument_id(create_test_spread_instrument())
        .raw_symbol(Symbol::from("(1)SPY C400_((1))SPY C410"))
        .asset_class(AssetClass::Equity)
        .exchange(Ustr::from("SMART"))
        .underlying(Ustr::from("SPY"))
        .strategy_type(Ustr::from("VERTICAL"))
        .activation_ns(UnixNanos::new(0))
        .expiration_ns(UnixNanos::new(0))
        .currency(Currency::USD())
        .price_precision(2)
        .price_increment(Price::from("0.01"))
        .multiplier(Quantity::from(100))
        .lot_size(Quantity::from(1))
        .ts_event(UnixNanos::new(0))
        .ts_init(UnixNanos::new(0))
        .build()
        .unwrap()
}

fn create_test_order_status(order_id: i32, status: &str) -> IBOrderStatus {
    IBOrderStatus {
        order_id,
        status: OrderStatusKind::from_str(status).unwrap(),
        filled: 0.0,
        remaining: 0.0,
        average_fill_price: Some(0.0),
        perm_id: 0,
        parent_id: 0,
        last_fill_price: Some(0.0),
        client_id: NATIVE_CLIENT_ID,
        why_held: String::new(),
        market_cap_price: Some(0.0),
    }
}

fn create_test_open_order(order_id: i32, status: &str, order_ref: &str) -> IBOrderData {
    IBOrderData {
        order_id,
        contract: Contract {
            contract_id: 12345,
            symbol: IBSymbol::from("AAPL"),
            security_type: SecurityType::Stock,
            exchange: Exchange::from("SMART"),
            currency: IBCurrency::from("USD"),
            ..Default::default()
        },
        order: IBOrder {
            account: String::from("001"),
            client_id: NATIVE_CLIENT_ID,
            order_ref: order_ref.to_string(),
            ..Default::default()
        },
        order_state: OrderState {
            status: OrderStatusKind::from_str(status).unwrap(),
            ..Default::default()
        },
    }
}

#[rstest]
#[case(false, "Submitted")]
#[case(true, "PreSubmitted")]
#[tokio::test]
async fn handle_order_update_ignores_deactivated_open_order(
    #[case] what_if: bool,
    #[case] status: &str,
) {
    let order_id = 7009;
    let client_order_id = ClientOrderId::from("O-DEACTIVATED");
    let equity = equity_aapl();
    let instrument_id = equity.id();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let instrument_provider = create_test_instrument_provider();
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let position_tracker = create_position_tracker();
    let mut open_order = create_test_open_order(order_id, status, client_order_id.as_str());
    open_order.order.what_if = what_if;
    open_order.order.deactivate = true;
    open_order.order.total_quantity = 1.0;

    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), 12345, 1);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    let result = InteractiveBrokersExecutionClient::handle_order_update(
        &OrderUpdate::OpenOrder(open_order),
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await;

    result.unwrap();
    assert!(exec_receiver.try_recv().is_err());
    let state = orders.lock().unwrap();
    assert_eq!(state.order_id_map.get(&client_order_id), Some(&order_id));
    assert_eq!(
        state.venue_order_id_map.get(&order_id),
        Some(&client_order_id)
    );
    let order = state.active_orders.get(&order_id).unwrap();
    assert_eq!(order.instrument_id, instrument_id);
    assert!(!order.accepted);
}

#[rstest]
fn test_remove_order_tracking_clears_submit_identity() {
    let order_id = 7008;
    let client_order_id = ClientOrderId::from("O-SUBMIT-FAIL");
    let instrument_id = create_test_stock_instrument();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);

    orders.lock().unwrap().track_order(
        order_id,
        TrackedOrder::new(
            client_order_id,
            TraderId::from("TRADER-001"),
            StrategyId::from("STRATEGY-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
        ),
    );

    InteractiveBrokersExecutionClient::remove_order_tracking(order_id, client_order_id, &orders)
        .unwrap();

    let state = orders.lock().unwrap();
    assert!(state.order_id_map.is_empty());
    assert!(state.venue_order_id_map.is_empty());
    assert!(state.active_orders.is_empty());
    assert!(state.terminal_orders.is_empty());
}

#[tokio::test]
async fn test_get_leg_position_standard_spread() {
    let spread_id = InstrumentId::new(
        Symbol::from("(1)SPY C400___((1))SPY C410"),
        Venue::from("SMART"),
    );
    let leg_id = InstrumentId::new(Symbol::from("SPY C400"), Venue::from("SMART"));

    let result = InteractiveBrokersExecutionClient::get_leg_position(&spread_id, &leg_id);
    assert_eq!(result, 0); // First leg is at position 0
}

#[tokio::test]
async fn test_get_leg_position_second_leg() {
    let spread_id = InstrumentId::new(
        Symbol::from("(1)SPY C400___((1))SPY C410"),
        Venue::from("SMART"),
    );
    let leg_id = InstrumentId::new(Symbol::from("SPY C410"), Venue::from("SMART"));

    let result = InteractiveBrokersExecutionClient::get_leg_position(&spread_id, &leg_id);
    assert_eq!(result, 1); // Second leg is at position 1
}

#[tokio::test]
async fn test_get_leg_position_ratio_spread() {
    let spread_id = InstrumentId::new(
        Symbol::from("(1)E4DN5 P6350___((2))E4DN5 P6355"),
        Venue::from("XCME"),
    );
    let leg_id = InstrumentId::new(Symbol::from("E4DN5 P6350"), Venue::from("XCME"));

    let result = InteractiveBrokersExecutionClient::get_leg_position(&spread_id, &leg_id);
    assert_eq!(result, 0);
}

#[tokio::test]
async fn test_get_leg_position_not_found() {
    let spread_id = InstrumentId::new(
        Symbol::from("(1)SPY C400___((1))SPY C410"),
        Venue::from("SMART"),
    );
    let leg_id = InstrumentId::new(Symbol::from("SPY C420"), Venue::from("SMART"));

    let result = InteractiveBrokersExecutionClient::get_leg_position(&spread_id, &leg_id);
    // Should fallback to position 0
    assert_eq!(result, 0);
}

#[rstest]
fn test_cached_instrument_ids_for_preload_deduplicates_spread_orders() {
    let instrument_provider = create_test_instrument_provider();
    let mut cache = Cache::default();
    let spread_instrument_id = create_test_spread_instrument();

    let order_one = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(spread_instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00"))
        .quantity(Quantity::from(1))
        .build();
    let order_two = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(spread_instrument_id)
        .client_order_id(ClientOrderId::from("O-SPREAD-002"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00"))
        .quantity(Quantity::from(2))
        .build();

    cache.add_order(order_one, None, None, false).unwrap();
    cache.add_order(order_two, None, None, false).unwrap();

    let spread_ids = InteractiveBrokersExecutionClient::cached_instrument_ids_for_preload(
        &cache,
        &instrument_provider,
        *IB_CLIENT_ID,
        AccountId::from("IB-DU123456"),
    );

    assert_eq!(spread_ids, vec![spread_instrument_id]);
}

#[rstest]
fn test_cached_instrument_ids_for_preload_includes_non_spread_orders() {
    let instrument_provider = create_test_instrument_provider();
    let mut cache = Cache::default();
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00"))
        .quantity(Quantity::from(1))
        .build();

    cache.add_order(order, None, None, false).unwrap();

    let spread_ids = InteractiveBrokersExecutionClient::cached_instrument_ids_for_preload(
        &cache,
        &instrument_provider,
        *IB_CLIENT_ID,
        AccountId::from("IB-DU123456"),
    );

    assert_eq!(spread_ids, vec![instrument_id]);
}

fn report_context(client: &InteractiveBrokersExecutionClient) -> IbReportContext {
    IbReportContext::new(
        Arc::clone(&client.instrument_provider),
        client.core.account_id,
    )
}

#[rstest]
fn test_fill_report_collector_uses_provider_resolved_stock_venue() {
    let (client, _, _) = create_test_execution_client();
    let equity = equity_aapl();
    let instrument_id = equity.id();
    client
        .instrument_provider
        .insert_test_instrument(InstrumentAny::from(equity), 265_598, 1);
    let exec_data = create_test_stock_execution_data(0, 123, "exec-aapl-001");
    let cmd = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let context = report_context(&client);
    let mut collector = FillReportCollector::new(&context, &cmd, UnixNanos::default());
    collector.push(Ok(Executions::ExecutionData(exec_data)));
    collector.push(Ok(Executions::CommissionReport(
        create_test_commission_report("exec-aapl-001", 1.25),
    )));

    let (evidence, combo_executions) = collector.finish();

    assert_eq!(evidence.reports.len(), 1);
    assert!(evidence.combo_leg_reports.is_empty());
    assert!(!evidence.missing_all);
    assert!(evidence.missing_instruments.is_empty());
    assert!(combo_executions.is_empty());
    let report = &evidence.reports[0];
    assert_eq!(report.instrument_id, instrument_id);
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("O-IB-001"))
    );
    assert_eq!(report.trade_id, TradeId::from("exec-aapl-001"));
    assert_eq!(report.venue_order_id, VenueOrderId::from("123"));
    assert_eq!(report.last_qty, Quantity::from(10));
    assert_eq!(report.last_px, Price::from("150.25"));
    assert_eq!(report.commission, Money::from("1.25 USD"));
}

#[rstest]
fn test_report_contract_resolution_preserves_canonical_opra_id() {
    let (client, _, _) = create_test_execution_client();
    let instrument_id = InstrumentId::from("SPY   250101C00400000.OPRA");
    client
        .instrument_provider
        .insert_test_contract_id_mapping(12_345, instrument_id);
    let exec_data = create_test_execution_data(123, "exec-opra-001", 1.0, 1.25, "BOT");

    let resolved = report_context(&client)
        .resolve_report_contract_instrument_id(&exec_data.contract)
        .unwrap();

    assert_eq!(resolved, instrument_id);
}

#[rstest]
fn test_report_contract_resolution_uses_cached_bag_spread_id() {
    let (client, _, _) = create_test_execution_client();
    let spread = create_test_option_spread();
    let instrument_id = spread.id;
    client
        .instrument_provider
        .insert_test_instrument(InstrumentAny::from(spread), 54321, 1);
    client
        .instrument_provider
        .insert_test_contract_id_mapping(12345, create_test_leg_instrument());
    client.instrument_provider.insert_test_contract_id_mapping(
        67890,
        InstrumentId::new(Symbol::from("SPY C410"), Venue::from("SMART")),
    );
    let exec_data = create_test_bag_execution_data(7001, "exec-spread-001");

    let resolved = report_context(&client)
        .resolve_report_contract_instrument_id(&exec_data.contract)
        .unwrap();

    assert_eq!(resolved, instrument_id);
}

#[tokio::test]
async fn test_handle_spread_execution_resolves_tracked_leg_after_alias_remap() {
    let instrument_provider = create_test_instrument_provider();
    let mut leg = equity_aapl();
    leg.id = create_test_leg_instrument();
    let leg_id = leg.id;
    let spread = create_test_option_spread();
    let spread_instrument_id = spread.id;
    instrument_provider.insert_test_instrument(InstrumentAny::from(leg), 12345, 1);
    instrument_provider.insert_test_instrument(InstrumentAny::from(spread), 54321, 1);
    instrument_provider.insert_test_contract_id_mapping(
        12345,
        InstrumentId::new(leg_id.symbol, Venue::from("CBOE")),
    );
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let exec_data = create_test_execution_data(213, "exec-001", 3.0, 5.25, "BOT");
    let client_order_id = ClientOrderId::from("O-001");
    let context = create_tracked_order_context(client_order_id, spread_instrument_id);
    insert_tracked_order(&orders, exec_data.execution.order_id, context.clone());
    let fill = SpreadFillContext {
        order_id: exec_data.execution.order_id,
        venue_order_id: VenueOrderId::from("213"),
        client_order_id,
        spread_instrument_id,
        commission: 1.0,
        commission_currency: "USD",
        ts_init: UnixNanos::new(0),
        account_id: AccountId::from("IB-001"),
    };

    let resolved = InteractiveBrokersExecutionClient::handle_spread_execution(
        &exec_data,
        &fill,
        &instrument_provider,
        &exec_sender.clone().into(),
        &orders,
        &context,
    )
    .await
    .unwrap();

    assert_eq!(resolved, Some(leg_id));

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
            assert_eq!(fill.instrument_id, leg_id);
        }
        other => panic!("unexpected leg event: {other:?}"),
    }
    assert!(exec_receiver.try_recv().is_err());
}

#[tokio::test]
async fn test_handle_spread_execution_emits_only_leg_fill_event() {
    let instrument_provider = create_test_instrument_provider();
    let mut leg = equity_aapl();
    leg.id = create_test_leg_instrument();
    let spread = create_test_option_spread();
    let spread_instrument_id = spread.id;
    let instrument_id = leg.id;
    instrument_provider.insert_test_instrument(InstrumentAny::from(leg), 12345, 1);
    instrument_provider.insert_test_instrument(InstrumentAny::from(spread), 54321, 1);
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);

    let exec_data = create_test_execution_data(213, "exec-001", 3.0, 5.25, "BOT");
    let client_order_id = ClientOrderId::from("O-001");
    let context = create_tracked_order_context(client_order_id, spread_instrument_id);
    let account_id = AccountId::from("IB-001");
    let ts_init = UnixNanos::new(0);

    insert_tracked_order(&orders, exec_data.execution.order_id, context.clone());

    let fill = SpreadFillContext {
        order_id: exec_data.execution.order_id,
        venue_order_id: VenueOrderId::from("213"),
        client_order_id,
        spread_instrument_id,
        commission: 1.0,
        commission_currency: "USD",
        ts_init,
        account_id,
    };

    InteractiveBrokersExecutionClient::handle_spread_execution(
        &exec_data,
        &fill,
        &instrument_provider,
        &exec_sender.clone().into(),
        &orders,
        &context,
    )
    .await
    .unwrap();

    let leg_event = exec_receiver.try_recv().unwrap();
    let leg_position =
        InteractiveBrokersExecutionClient::get_leg_position(&spread_instrument_id, &instrument_id);

    match leg_event {
        ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
            assert_eq!(fill.trader_id, context.trader_id);
            assert_eq!(fill.strategy_id, context.strategy_id);
            assert_eq!(fill.instrument_id, instrument_id);
            assert_eq!(
                fill.client_order_id,
                ClientOrderId::from("O-001-LEG-SPY C400")
            );
            assert_eq!(
                fill.venue_order_id,
                VenueOrderId::new(format!(
                    "{}-LEG-{leg_position}",
                    exec_data.execution.order_id
                ))
            );
            assert_eq!(fill.account_id, account_id);
            assert_eq!(
                fill.trade_id,
                TradeId::new(format!("exec-001-{leg_position}"))
            );
            assert_eq!(fill.order_side, OrderSide::Buy);
            assert_eq!(fill.last_qty, Quantity::from(3));
            assert_eq!(fill.last_px, Price::from("5.25"));
            assert_eq!(fill.commission, Some(Money::from("1.00 USD")));
            assert_eq!(fill.position_id, None);
        }
        other => panic!("unexpected leg event: {other:?}"),
    }

    assert!(exec_receiver.try_recv().is_err());
    let state = orders.lock().unwrap();
    let order = state.order(exec_data.execution.order_id).unwrap();
    assert_eq!(order.spread_fill_ids.len(), 1);
}

#[tokio::test]
async fn test_handle_spread_execution_rejects_non_leg_execution() {
    let instrument_provider = create_test_instrument_provider();
    let equity = equity_aapl();
    let spread = create_test_option_spread();
    let spread_instrument_id = spread.id;
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), 12345, 1);
    instrument_provider.insert_test_instrument(InstrumentAny::from(spread), 54321, 1);
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let exec_data = create_test_execution_data(213, "exec-001", 3.0, 5.25, "BOT");
    let client_order_id = ClientOrderId::from("O-001");
    let context = create_tracked_order_context(client_order_id, spread_instrument_id);
    insert_tracked_order(&orders, exec_data.execution.order_id, context.clone());

    let fill = SpreadFillContext {
        order_id: exec_data.execution.order_id,
        venue_order_id: VenueOrderId::from("213"),
        client_order_id,
        spread_instrument_id,
        commission: 1.0,
        commission_currency: "USD",
        ts_init: UnixNanos::new(0),
        account_id: AccountId::from("IB-001"),
    };

    let error = InteractiveBrokersExecutionClient::handle_spread_execution(
        &exec_data,
        &fill,
        &instrument_provider,
        &exec_sender.clone().into(),
        &orders,
        &context,
    )
    .await
    .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("Execution instrument AAPL.XNAS is not a leg of spread {spread_instrument_id}")
    );
    assert!(exec_receiver.try_recv().is_err());
}

#[tokio::test]
async fn test_handle_spread_execution_duplicate_detection() {
    let instrument_provider = create_test_instrument_provider();
    let (exec_sender, _exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);

    let exec_data = create_test_execution_data(213, "exec-001", 3.0, 5.25, "BOT");
    let client_order_id = ClientOrderId::from("O-001");
    let spread_instrument_id = create_test_spread_instrument();
    let context = create_tracked_order_context(client_order_id, spread_instrument_id);
    let account_id = AccountId::from("IB-001");
    let ts_init = UnixNanos::new(0);

    insert_tracked_order(&orders, exec_data.execution.order_id, context.clone());
    // Pre-populate tracking with the fill ID to simulate duplicate
    {
        let mut state = orders.lock().unwrap();
        state
            .order_mut(exec_data.execution.order_id)
            .unwrap()
            .spread_fill_ids
            .insert("exec-001".to_string());
    }

    let fill = SpreadFillContext {
        order_id: exec_data.execution.order_id,
        venue_order_id: VenueOrderId::from("213"),
        client_order_id,
        spread_instrument_id,
        commission: 1.0,
        commission_currency: "USD",
        ts_init,
        account_id,
    };

    let result = InteractiveBrokersExecutionClient::handle_spread_execution(
        &exec_data,
        &fill,
        &instrument_provider,
        &exec_sender.clone().into(),
        &orders,
        &context,
    )
    .await;

    // Should return Ok(()) immediately without processing duplicate
    assert!(result.is_ok());
}

#[rstest]
#[case::by_perm_id(0, 0, 9001, "")]
#[case::by_order_ref(NATIVE_CLIENT_ID, 214, 0, "O-001")]
#[tokio::test]
async fn test_spread_leg_execution_correlated_to_tracked_order_fills_the_leg(
    #[case] client_id: i32,
    #[case] order_id: i32,
    #[case] perm_id: i64,
    #[case] order_ref: &str,
) {
    let instrument_provider = create_test_instrument_provider();
    let mut leg = equity_aapl();
    leg.id = create_test_leg_instrument();
    let leg_id = leg.id;
    let spread = create_test_option_spread();
    let spread_instrument_id = spread.id;
    instrument_provider.insert_test_instrument(InstrumentAny::from(leg), 12345, 1);
    instrument_provider.insert_test_instrument(InstrumentAny::from(spread), 54321, 1);
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let client_order_id = ClientOrderId::from("O-001");
    let mut context = create_tracked_order_context(client_order_id, spread_instrument_id);
    context.accepted = true;
    context.perm_id = 9001;
    insert_tracked_order(&orders, 213, context);
    let mut exec_data = create_test_execution_data(order_id, "exec-001", 3.0, 5.25, "BOT");
    exec_data.execution.client_id = client_id;
    exec_data.execution.perm_id = perm_id;
    exec_data.execution.order_reference = order_ref.to_string();
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    commission_cache
        .lock()
        .insert(String::from("exec-001"), (1.0, String::from("USD")));
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();

    InteractiveBrokersExecutionClient::handle_execution_data(
        &exec_data,
        &orders,
        &instrument_provider,
        &exec_sender.into(),
        UnixNanos::new(31),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        None,
        &create_position_tracker(),
        None,
    )
    .await
    .unwrap();

    let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = exec_receiver.try_recv().unwrap()
    else {
        panic!("expected a leg fill");
    };

    assert_eq!(fill.instrument_id, leg_id);
    assert_eq!(
        fill.client_order_id,
        ClientOrderId::from("O-001-LEG-SPY C400")
    );
    assert_eq!(fill.venue_order_id, VenueOrderId::from("PERM-9001-LEG-0"));
    assert!(exec_receiver.try_recv().is_err());
    assert_eq!(
        orders.lock().unwrap().order(213).unwrap().spread_fill_ids,
        AHashSet::from([String::from("exec-001")])
    );
}

#[rstest]
fn test_update_order_avg_price_allows_negative_spread_avg_fill_price() {
    let order_id = 7002;
    let instrument_provider = create_test_instrument_provider();
    let spread = create_test_option_spread();
    let spread_instrument_id = spread.id;
    let client_order_id = ClientOrderId::from("O-COMBO-NEG-001");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);

    instrument_provider.insert_test_instrument(InstrumentAny::from(spread), 54321, 1);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, spread_instrument_id),
    );

    InteractiveBrokersExecutionClient::update_order_avg_price(
        order_id,
        &spread_instrument_id,
        -2.25,
        3.0,
        &instrument_provider,
        &orders,
    )
    .unwrap();

    let state = orders.lock().unwrap();
    let order = state.order(order_id).unwrap();
    let avg_px = order.avg_px.unwrap();
    assert_eq!(avg_px, Price::from("-2.25"));
}

#[rstest]
fn test_update_order_avg_price_divides_magnified_avg_fill_price() {
    let order_id = 7003;
    let instrument_provider = create_test_instrument_provider();
    let instrument = equity_aapl_itch();
    let instrument_id = instrument.id();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);

    instrument_provider.insert_test_instrument(InstrumentAny::from(instrument), 265_598, 100);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(ClientOrderId::from("O-MAGNIFIED-001"), instrument_id),
    );

    InteractiveBrokersExecutionClient::update_order_avg_price(
        order_id,
        &instrument_id,
        425.25,
        1.0,
        &instrument_provider,
        &orders,
    )
    .unwrap();

    let state = orders.lock().unwrap();
    assert_eq!(
        state.order(order_id).unwrap().avg_px,
        Some(Price::from("4.2525"))
    );
}

#[rstest]
fn test_track_pending_cancel_marks_once_without_emitting() {
    let order_id = 7002;
    let client_order_id = ClientOrderId::from("O-CANCEL-002");
    let instrument_id = create_test_spread_instrument();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let tracked = create_tracked_order_context(client_order_id, instrument_id);
    let (trader_id, strategy_id) = (tracked.trader_id, tracked.strategy_id);
    insert_tracked_order(&orders, order_id, tracked);

    let first =
        InteractiveBrokersExecutionClient::track_pending_cancel(client_order_id, &orders, None)
            .unwrap();
    let second =
        InteractiveBrokersExecutionClient::track_pending_cancel(client_order_id, &orders, None)
            .unwrap();

    assert_eq!(first, Some((trader_id, strategy_id, instrument_id)));
    assert_eq!(second, None);
    assert!(orders.lock().unwrap().active_orders[&order_id].pending_cancel);
}

#[tokio::test]
async fn test_overlapping_pending_cancel_commands_clear_causation_on_cancel() {
    let instrument_provider = create_test_instrument_provider();
    let spread = create_test_option_spread();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let order_id = 7003;
    let client_order_id = ClientOrderId::from("O-CANCEL-OVERLAP");
    let instrument_id = spread.id;

    instrument_provider.insert_test_instrument(InstrumentAny::from(spread), 54321, 1);
    let mut tracked = create_tracked_order_context(client_order_id, instrument_id);
    tracked.accepted = true;
    insert_tracked_order(&orders, order_id, tracked);

    let first_cmd_id = UUID4::new();
    let second_cmd_id = UUID4::new();

    InteractiveBrokersExecutionClient::emit_order_pending_cancel(
        order_id,
        client_order_id,
        VenueOrderId::from(order_id.to_string()),
        &orders,
        &exec_sender.clone().into(),
        UnixNanos::new(1),
        AccountId::from("IB-001"),
        Some(first_cmd_id),
    )
    .unwrap();

    // A venue PendingCancel echo (None) must preserve the single pending cancel causation
    InteractiveBrokersExecutionClient::emit_order_pending_cancel(
        order_id,
        client_order_id,
        VenueOrderId::from(order_id.to_string()),
        &orders,
        &exec_sender.clone().into(),
        UnixNanos::new(2),
        AccountId::from("IB-001"),
        None,
    )
    .unwrap();

    {
        let state = orders.lock().unwrap();
        let tracked = &state.active_orders[&order_id];
        assert_eq!(tracked.pending_cancel_command_id, Some(first_cmd_id));
        assert!(!tracked.pending_cancel_ambiguous);
    }

    // A second distinct cancel command (such as CancelAllOrders) makes causation ambiguous
    InteractiveBrokersExecutionClient::emit_order_pending_cancel(
        order_id,
        client_order_id,
        VenueOrderId::from(order_id.to_string()),
        &orders,
        &exec_sender.clone().into(),
        UnixNanos::new(3),
        AccountId::from("IB-001"),
        Some(second_cmd_id),
    )
    .unwrap();

    {
        let state = orders.lock().unwrap();
        let tracked = &state.active_orders[&order_id];
        assert_eq!(tracked.pending_cancel_command_id, None);
        assert!(tracked.pending_cancel_ambiguous);
    }

    let pending_cancel = match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::PendingCancel(event)) => event,
        other => panic!("expected OrderPendingCancel, was {other:?}"),
    };

    assert_eq!(pending_cancel.causation_id, Some(first_cmd_id));
    assert!(exec_receiver.try_recv().is_err());

    let status = create_test_order_status(order_id, "Cancelled");
    InteractiveBrokersExecutionClient::handle_order_status(
        &status,
        &orders,
        &instrument_provider,
        &exec_sender.into(),
        UnixNanos::new(4),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        None,
    )
    .await
    .unwrap();

    let canceled = match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Canceled(event)) => event,
        other => panic!("expected OrderCanceled, was {other:?}"),
    };

    assert_eq!(canceled.causation_id, None);
    let terminal = orders
        .lock()
        .unwrap()
        .terminal_orders
        .get(&order_id)
        .unwrap()
        .clone();
    assert!(!terminal.pending_cancel);
    assert!(!terminal.pending_cancel_ambiguous);
    assert_eq!(terminal.pending_cancel_command_id, None);
}

#[rstest]
fn test_emit_order_pending_cancel_is_idempotent() {
    let order_id = 7001;
    let client_order_id = ClientOrderId::from("O-CANCEL-001");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();

    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, create_test_spread_instrument()),
    );

    InteractiveBrokersExecutionClient::emit_order_pending_cancel(
        order_id,
        client_order_id,
        VenueOrderId::from(order_id.to_string()),
        &orders,
        &exec_sender.clone().into(),
        UnixNanos::new(1),
        AccountId::from("IB-001"),
        None,
    )
    .unwrap();
    InteractiveBrokersExecutionClient::emit_order_pending_cancel(
        order_id,
        client_order_id,
        VenueOrderId::from(order_id.to_string()),
        &orders,
        &exec_sender.into(),
        UnixNanos::new(1),
        AccountId::from("IB-001"),
        None,
    )
    .unwrap();

    let first = exec_receiver.try_recv().unwrap();
    assert!(matches!(
        first,
        ExecutionEvent::Order(OrderEventAny::PendingCancel(_))
    ));
    assert!(exec_receiver.try_recv().is_err());
    assert!(
        orders
            .lock()
            .unwrap()
            .order(order_id)
            .unwrap()
            .pending_cancel
    );
}

#[tokio::test]
async fn test_handle_order_status_canceled_emits_canceled_event() {
    let instrument_provider = create_test_instrument_provider();
    let spread = create_test_option_spread();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let order_id = 7001;
    let client_order_id = ClientOrderId::from("O-CANCEL-002");
    let instrument_id = spread.id;

    instrument_provider.insert_test_instrument(InstrumentAny::from(spread), 54321, 1);

    let mut order = create_tracked_order_context(client_order_id, instrument_id);
    order.pending_cancel = true;
    insert_tracked_order(&orders, order_id, order);
    let mut status = create_test_order_status(order_id, "Cancelled");
    status.filled = 1.0;
    status.average_fill_price = Some(2.25);

    InteractiveBrokersExecutionClient::handle_order_status(
        &status,
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        UnixNanos::new(1),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        None,
    )
    .await
    .unwrap();

    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Accepted(event))
            if event.client_order_id == client_order_id
    ));

    match exec_receiver.try_recv().unwrap() {
        ExecutionEvent::Order(OrderEventAny::Canceled(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.instrument_id, instrument_id);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    let state = orders.lock().unwrap();
    assert!(state.order_id_map.is_empty());
    assert!(state.venue_order_id_map.is_empty());
    assert!(state.active_orders.is_empty());
    let order = state.terminal_orders.get(&order_id).unwrap();
    assert!(!order.pending_cancel);
}

#[tokio::test]
async fn test_opra_cancel_status_preserves_canonical_instrument_identity() {
    let state = SubmitTrackingState::new();
    let order_id = 7_002;
    let client_order_id = ClientOrderId::from("O-OPRA-CANCEL-001");
    let instrument_id = InstrumentId::from("SPY   250101C00400000.OPRA");
    state.cache(
        order_id,
        client_order_id,
        instrument_id,
        TraderId::from("TRADER-001"),
        StrategyId::from("STRATEGY-001"),
    );

    let instrument_provider = create_test_instrument_provider();
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();

    InteractiveBrokersExecutionClient::handle_order_status(
        &create_test_order_status(order_id, "Cancelled"),
        &state.0,
        &instrument_provider,
        &exec_sender.clone().into(),
        UnixNanos::new(1),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        None,
    )
    .await
    .unwrap();

    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Accepted(event))
            if event.instrument_id == instrument_id
    ));
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Canceled(event))
            if event.instrument_id == instrument_id
                && event.client_order_id == client_order_id
    ));
    assert!(exec_receiver.try_recv().is_err());
    let state = state.0.lock().unwrap();
    assert_eq!(
        state.terminal_orders.get(&order_id).unwrap().instrument_id,
        instrument_id
    );
}

#[tokio::test]
async fn test_process_order_update_stream_emits_accepted_then_canceled() {
    let instrument_provider = create_test_instrument_provider();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let position_tracker = create_position_tracker();
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let (update_sender, update_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(update_receiver);
    let order_id = 7002;
    let client_order_id = ClientOrderId::from("O-STREAM-001");
    let instrument_id = create_test_spread_instrument();

    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    update_sender
        .send(Ok(OrderUpdate::OpenOrder(create_test_open_order(
            order_id,
            "Submitted",
            "",
        ))))
        .unwrap();
    update_sender
        .send(Ok(OrderUpdate::OrderStatus(create_test_order_status(
            order_id,
            "Cancelled",
        ))))
        .unwrap();
    drop(update_sender);

    InteractiveBrokersExecutionClient::process_order_update_stream(
        &mut subscription,
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await;

    let accepted_event = exec_receiver.try_recv().unwrap();
    assert!(matches!(
        accepted_event,
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));

    let canceled_event = exec_receiver.try_recv().unwrap();
    assert!(matches!(
        canceled_event,
        ExecutionEvent::Order(OrderEventAny::Canceled(_))
    ));
}

#[tokio::test]
async fn test_process_order_update_stream_clears_market_order_update_prices() {
    let instrument_provider = create_test_instrument_provider();
    let equity = equity_aapl();
    let order_id = 7005;
    let contract_id = 12347;
    let client_order_id = ClientOrderId::from("O-STREAM-MKT-UPDATE");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let (update_sender, update_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(update_receiver);

    let instrument_id = equity.id();
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), contract_id, 1);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    let mut open_order = create_test_open_order(order_id, "Submitted", "");
    open_order.contract.contract_id = contract_id;
    open_order.order.total_quantity = 10.0;
    open_order.order.order_type = "MKT".to_string();
    open_order.order.limit_price = Some(150.25);
    open_order.order.aux_price = Some(149.75);

    update_sender
        .send(Ok(OrderUpdate::OpenOrder(open_order)))
        .unwrap();
    drop(update_sender);

    InteractiveBrokersExecutionClient::process_order_update_stream(
        &mut subscription,
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &create_position_tracker(),
        None,
    )
    .await;

    let accepted_event = exec_receiver.try_recv().unwrap();
    assert!(matches!(
        accepted_event,
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));

    let updated_event = exec_receiver.try_recv().unwrap();
    match updated_event {
        ExecutionEvent::Order(OrderEventAny::Updated(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.quantity, Quantity::from(10));
            assert_eq!(event.price, None);
            assert_eq!(event.trigger_price, None);
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[rstest]
#[case::missing(false)]
#[case::pending_sentinel(true)]
#[tokio::test(start_paused = true)]
async fn execution_without_commission_flushes_with_zero_marker(#[case] sentinel: bool) {
    let instrument_provider = create_test_instrument_provider();
    let equity = equity_aapl();
    let order_id = 7008;
    let contract_id = 12349;
    let client_order_id = ClientOrderId::from("O-STREAM-NO-COMMISSION");
    let position_tracker = create_position_tracker();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let instrument_id = equity.id();
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), contract_id, 1);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    let mut exec_data =
        create_test_execution_data(order_id, "exec-no-commission", 1.0, 50.0, "BOT");
    exec_data.contract.contract_id = contract_id;
    exec_data.contract.security_type = SecurityType::Stock;
    exec_data.contract.symbol = IBSymbol::from("AAPL");
    exec_data.contract.exchange = Exchange::from("SMART");
    exec_data.contract.currency = IBCurrency::from("USD");
    let execution_id = exec_data.execution.execution_id.clone();
    let received_at = tokio::time::Instant::now();
    pending_execution_cache
        .lock()
        .insert(execution_id.clone(), (received_at, exec_data));
    if sentinel {
        let report = create_test_commission_report(&execution_id, parse::PENDING_COMMISSION);
        let update = OrderUpdate::CommissionReport(report);
        InteractiveBrokersExecutionClient::handle_order_update(
            &update,
            &orders,
            &instrument_provider,
            &exec_sender.clone().into(),
            get_atomic_clock_realtime(),
            AccountId::from("IB-001"),
            Ustr::from("001"),
            &commission_cache,
            &pending_execution_cache,
            &position_tracker,
            None,
        )
        .await
        .unwrap();
        assert!(exec_receiver.try_recv().is_err());
        assert!(pending_execution_cache.lock().contains_key(&execution_id));
    }

    tokio::time::advance(Duration::from_secs(5)).await;
    InteractiveBrokersExecutionClient::flush_executions_without_commission(
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await
    .unwrap();

    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Accepted(event))
            if event.client_order_id == client_order_id
    ));
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Filled(event))
            if event.client_order_id == client_order_id
                && event.commission == Some(Money::new(0.0, Currency::USD()))
    ));
    assert!(exec_receiver.try_recv().is_err());
    assert!(pending_execution_cache.lock().is_empty());
    assert!(commission_cache.lock().is_empty());
}

#[rstest]
#[tokio::test]
async fn test_commission_report_after_zero_commission_flush_is_not_cached() {
    let instrument_provider = create_test_instrument_provider();
    let equity = equity_aapl();
    let order_id = 7009;
    let contract_id = 12350;
    let client_order_id = ClientOrderId::from("O-STREAM-LATE-COMMISSION");
    let position_tracker = create_position_tracker();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let exec_sender: EventSender<ExecutionEvent> = exec_sender.into();
    let clock = nautilus_core::time::get_atomic_clock_realtime();
    let instrument_id = equity.id();
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), contract_id, 1);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    let mut exec_data =
        create_test_execution_data(order_id, "exec-late-commission", 1.0, 50.0, "BOT");
    exec_data.contract.contract_id = contract_id;
    exec_data.contract.security_type = SecurityType::Stock;
    exec_data.contract.symbol = IBSymbol::from("AAPL");
    exec_data.contract.exchange = Exchange::from("SMART");
    exec_data.contract.currency = IBCurrency::from("USD");
    pending_execution_cache.lock().insert(
        exec_data.execution.execution_id.clone(),
        (
            tokio::time::Instant::now() - Duration::from_secs(5),
            exec_data,
        ),
    );
    InteractiveBrokersExecutionClient::flush_executions_without_commission(
        &orders,
        &instrument_provider,
        &exec_sender,
        clock,
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await
    .unwrap();

    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Filled(event))
            if event.commission == Some(Money::new(0.0, Currency::USD()))
    ));

    // IB's pending sentinel, the late report, then the late report repeated
    for commission in [-1.0, 1.25, 1.25] {
        InteractiveBrokersExecutionClient::handle_order_update(
            &OrderUpdate::CommissionReport(CommissionReport {
                execution_id: String::from("exec-late-commission"),
                commission,
                currency: String::from("USD"),
                realized_pnl: None,
                yields: None,
                yield_redemption_date: String::new(),
            }),
            &orders,
            &instrument_provider,
            &exec_sender,
            clock,
            AccountId::from("IB-001"),
            Ustr::from("001"),
            &commission_cache,
            &pending_execution_cache,
            &position_tracker,
            None,
        )
        .await
        .unwrap();
    }

    assert!(exec_receiver.try_recv().is_err());
    assert!(commission_cache.lock().is_empty());
}

// IB can replay an execDetails after its fill went out at zero commission. Whether the replay
// comes before or after the late fee, only the original fill is emitted and the fee is reported
// as not applied rather than cached.
#[rstest]
#[case::replay_before_late_fee(true)]
#[case::replay_after_late_fee(false)]
#[tokio::test(start_paused = true)]
async fn test_exec_details_replay_after_zero_commission_flush_emits_no_fill(
    #[case] replay_first: bool,
) {
    let instrument_provider = create_test_instrument_provider();
    let equity = equity_aapl();
    let order_id = 7011;
    let contract_id = 12352;
    let client_order_id = ClientOrderId::from("O-STREAM-REPLAYED-EXECUTION");
    let position_tracker = create_position_tracker();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let exec_sender: EventSender<ExecutionEvent> = exec_sender.into();
    let clock = nautilus_core::time::get_atomic_clock_realtime();
    let account_id = AccountId::from("IB-001");
    let ib_account = Ustr::from("001");
    let instrument_id = equity.id();
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), contract_id, 1);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    let mut exec_data = create_test_execution_data(order_id, "exec-replayed", 1.0, 50.0, "BOT");
    exec_data.contract.contract_id = contract_id;
    exec_data.contract.security_type = SecurityType::Stock;
    exec_data.contract.symbol = IBSymbol::from("AAPL");
    exec_data.contract.exchange = Exchange::from("SMART");
    exec_data.contract.currency = IBCurrency::from("USD");
    pending_execution_cache.lock().insert(
        exec_data.execution.execution_id.clone(),
        (tokio::time::Instant::now(), exec_data.clone()),
    );
    tokio::time::advance(Duration::from_secs(6)).await;
    InteractiveBrokersExecutionClient::flush_executions_without_commission(
        &orders,
        &instrument_provider,
        &exec_sender,
        clock,
        account_id,
        ib_account,
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await
    .unwrap();

    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Filled(event))
            if event.commission == Some(Money::new(0.0, Currency::USD()))
    ));

    let replay = OrderUpdate::ExecutionData(exec_data);
    let late_fee = OrderUpdate::CommissionReport(CommissionReport {
        execution_id: String::from("exec-replayed"),
        commission: 1.25,
        currency: String::from("USD"),
        realized_pnl: None,
        yields: None,
        yield_redemption_date: String::new(),
    });
    let updates = if replay_first {
        [&replay, &late_fee]
    } else {
        [&late_fee, &replay]
    };

    for update in updates {
        InteractiveBrokersExecutionClient::handle_order_update(
            update,
            &orders,
            &instrument_provider,
            &exec_sender,
            clock,
            account_id,
            ib_account,
            &commission_cache,
            &pending_execution_cache,
            &position_tracker,
            None,
        )
        .await
        .unwrap();
    }
    tokio::time::advance(Duration::from_secs(6)).await;
    InteractiveBrokersExecutionClient::flush_executions_without_commission(
        &orders,
        &instrument_provider,
        &exec_sender,
        clock,
        account_id,
        ib_account,
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await
    .unwrap();

    assert!(exec_receiver.try_recv().is_err());
    assert!(pending_execution_cache.lock().is_empty());
    assert!(commission_cache.lock().is_empty());
}

#[rstest]
#[tokio::test]
async fn test_process_order_update_stream_pairs_commission_report_before_execution() {
    let instrument_provider = create_test_instrument_provider();
    let equity = equity_aapl();
    let order_id = 7010;
    let contract_id = 12351;
    let client_order_id = ClientOrderId::from("O-STREAM-EARLY-COMMISSION");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let (update_sender, update_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(update_receiver);
    let instrument_id = equity.id();
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), contract_id, 1);
    let mut context = create_tracked_order_context(client_order_id, instrument_id);
    context.accepted = true;
    insert_tracked_order(&orders, order_id, context);

    let mut exec_data =
        create_test_execution_data(order_id, "exec-early-commission", 100.0, 50.0, "BOT");
    exec_data.contract.contract_id = contract_id;
    exec_data.contract.security_type = SecurityType::Stock;
    exec_data.contract.symbol = IBSymbol::from("AAPL");
    exec_data.contract.exchange = Exchange::from("SMART");
    exec_data.contract.currency = IBCurrency::from("USD");
    exec_data.execution.order_reference.clear();
    update_sender
        .send(Ok(OrderUpdate::CommissionReport(CommissionReport {
            execution_id: String::from("exec-early-commission"),
            commission: 1.25,
            currency: String::from("USD"),
            realized_pnl: None,
            yields: None,
            yield_redemption_date: String::new(),
        })))
        .unwrap();
    update_sender
        .send(Ok(OrderUpdate::ExecutionData(exec_data)))
        .unwrap();
    drop(update_sender);

    InteractiveBrokersExecutionClient::process_order_update_stream(
        &mut subscription,
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &create_position_tracker(),
        None,
    )
    .await;

    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Filled(event))
            if event.trade_id == TradeId::from("exec-early-commission")
                && event.commission == Some(Money::new(1.25, Currency::USD()))
    ));
    assert!(exec_receiver.try_recv().is_err());
    assert!(commission_cache.lock().is_empty());
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn test_process_order_update_stream_emits_fill_after_commission_report(
    #[case] already_accepted: bool,
) {
    let instrument_provider = create_test_instrument_provider();
    let equity = equity_aapl();
    let order_id = 7003;
    let contract_id = 12345;
    let client_order_id = ClientOrderId::from("O-STREAM-002");
    let position_tracker = create_position_tracker();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let (update_sender, update_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(update_receiver);

    let instrument_id = equity.id();
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), contract_id, 1);
    let mut context = create_tracked_order_context(client_order_id, instrument_id);
    context.accepted = already_accepted;
    insert_tracked_order(&orders, order_id, context);

    let mut exec_data = create_test_execution_data(order_id, "exec-stream-001", 100.0, 50.0, "BOT");
    exec_data.contract.contract_id = contract_id;
    exec_data.contract.security_type = SecurityType::Stock;
    exec_data.contract.symbol = IBSymbol::from("AAPL");
    exec_data.contract.exchange = Exchange::from("SMART");
    exec_data.contract.currency = IBCurrency::from("USD");
    exec_data.execution.order_reference.clear();

    update_sender
        .send(Ok(OrderUpdate::ExecutionData(exec_data)))
        .unwrap();
    update_sender
        .send(Ok(OrderUpdate::CommissionReport(CommissionReport {
            execution_id: String::from("exec-stream-001"),
            commission: 1.25,
            currency: String::from("USD"),
            realized_pnl: None,
            yields: None,
            yield_redemption_date: String::new(),
        })))
        .unwrap();

    drop(update_sender);

    InteractiveBrokersExecutionClient::process_order_update_stream(
        &mut subscription,
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await;

    if !already_accepted {
        let accepted_event = exec_receiver.try_recv().unwrap();
        assert!(matches!(
            accepted_event,
            ExecutionEvent::Order(OrderEventAny::Accepted(event))
                if event.client_order_id == client_order_id
        ));
    }

    let fill_event = exec_receiver.try_recv().unwrap();
    match fill_event {
        ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
            assert_eq!(fill.trader_id, TraderId::from("TRADER-001"));
            assert_eq!(fill.strategy_id, StrategyId::from("STRATEGY-001"));
            assert_eq!(fill.client_order_id, client_order_id);
            assert_eq!(fill.instrument_id, instrument_id);
            assert_eq!(fill.trade_id, TradeId::from("exec-stream-001"));
            assert_eq!(fill.order_side, OrderSide::Buy);
            assert_eq!(fill.order_type, OrderType::Limit);
            assert_eq!(fill.last_qty, Quantity::from(100));
            assert_eq!(fill.last_px, Price::from("50"));
            assert_eq!(fill.currency, Currency::USD());
            assert_eq!(fill.commission, Some(Money::new(1.25, Currency::USD())));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    assert!(commission_cache.lock().is_empty());
    assert_eq!(
        check_external_position_change(&position_tracker, contract_id, Decimal::from(100),).await,
        None,
    );
    assert!(exec_receiver.try_recv().is_err());
}

#[tokio::test]
async fn test_process_order_update_stream_retains_terminal_identity_for_late_fill() {
    let instrument_provider = create_test_instrument_provider();
    let equity = equity_aapl();
    let order_id = 7006;
    let contract_id = 12348;
    let client_order_id = ClientOrderId::from("O-STREAM-LATE-FILL");
    let instrument_id = equity.id();
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let (update_sender, update_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(update_receiver);

    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), contract_id, 1);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    let mut exec_data =
        create_test_execution_data(order_id, "exec-stream-late", 100.0, 50.0, "BOT");
    exec_data.contract.contract_id = contract_id;
    exec_data.contract.security_type = SecurityType::Stock;
    exec_data.contract.symbol = IBSymbol::from("AAPL");
    exec_data.contract.exchange = Exchange::from("SMART");
    exec_data.contract.currency = IBCurrency::from("USD");
    exec_data.execution.order_reference.clear();

    update_sender
        .send(Ok(OrderUpdate::OrderStatus(create_test_order_status(
            order_id, "Filled",
        ))))
        .unwrap();
    update_sender
        .send(Ok(OrderUpdate::ExecutionData(exec_data)))
        .unwrap();
    drop(update_sender);

    InteractiveBrokersExecutionClient::process_order_update_stream(
        &mut subscription,
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &create_position_tracker(),
        None,
    )
    .await;

    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Accepted(event))
            if event.client_order_id == client_order_id
    ));
    assert!(
        pending_execution_cache
            .lock()
            .contains_key(&String::from("exec-stream-late"))
    );
    assert!(exec_receiver.try_recv().is_err());

    let (update_sender, update_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(update_receiver);
    update_sender
        .send(Ok(OrderUpdate::CommissionReport(CommissionReport {
            execution_id: String::from("exec-stream-late"),
            commission: 1.25,
            currency: String::from("USD"),
            realized_pnl: None,
            yields: None,
            yield_redemption_date: String::new(),
        })))
        .unwrap();

    drop(update_sender);

    InteractiveBrokersExecutionClient::process_order_update_stream(
        &mut subscription,
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &create_position_tracker(),
        None,
    )
    .await;

    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Filled(event))
            if event.client_order_id == client_order_id
                && event.trade_id == TradeId::from("exec-stream-late")
    ));
    assert!(exec_receiver.try_recv().is_err());
    assert!(pending_execution_cache.lock().is_empty());
    let state = orders.lock().unwrap();
    assert!(state.active_orders.is_empty());
    let terminal_context = state.terminal_orders.get(&order_id).unwrap();
    assert!(terminal_context.accepted);
    assert_eq!(terminal_context.client_order_id, client_order_id);
}

#[tokio::test]
async fn test_process_order_update_stream_retains_terminal_combo_routing() {
    let instrument_provider = create_test_instrument_provider();
    let spread = create_test_option_spread();
    let order_id = 7007;
    let client_order_id = ClientOrderId::from("O-STREAM-LATE-COMBO");
    let instrument_id = spread.id;
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();

    let (long_leg, short_leg) = insert_test_spread_legs(&instrument_provider);
    instrument_provider.insert_test_instrument(InstrumentAny::from(spread), 54321, 1);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, instrument_id),
    );

    let mut status = create_test_order_status(order_id, "Filled");
    status.filled = 1.0;
    status.average_fill_price = Some(2.25);
    let executions = create_test_combo_executions(order_id, "exec-stream-late-combo", 1.0);
    let replayed_executions = executions.clone();
    let mut updates = vec![OrderUpdate::OrderStatus(status)];
    updates.extend(executions);

    run_order_update_stream(
        updates,
        &orders,
        &instrument_provider,
        &exec_sender,
        &commission_cache,
        &pending_execution_cache,
    )
    .await;

    // IB reports the combo execution first; its fill goes out after both leg fills
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Accepted(event))
            if event.client_order_id == client_order_id
    ));
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Filled(event))
            if event.instrument_id == short_leg
                && event.order_side == OrderSide::Sell
                && event.last_px == Price::from("1.25")
                && event.commission == Some(Money::from("0.80 USD"))
    ));
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Filled(event))
            if event.instrument_id == long_leg
                && event.order_side == OrderSide::Buy
                && event.last_px == Price::from("3.50")
                && event.commission == Some(Money::from("0.80 USD"))
    ));
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Filled(event))
            if event.client_order_id == client_order_id
                && event.instrument_id == instrument_id
                && event.last_px == Price::from("2.25")
                && event.commission == Some(Money::from("0.00 USD"))
    ));
    assert!(exec_receiver.try_recv().is_err());
    {
        let state = orders.lock().unwrap();
        assert!(state.active_orders.is_empty());
        assert!(state.terminal_orders.contains_key(&order_id));
    }

    run_order_update_stream(
        replayed_executions,
        &orders,
        &instrument_provider,
        &exec_sender,
        &commission_cache,
        &pending_execution_cache,
    )
    .await;

    assert!(exec_receiver.try_recv().is_err());
}

#[tokio::test]
async fn test_spread_fill_waits_for_split_leg_executions() {
    let instrument_provider = create_test_instrument_provider();
    let spread = create_test_option_spread();
    let order_id = 7008;
    let client_order_id = ClientOrderId::from("O-SPLIT-LEGS");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let exec_sender: EventSender<ExecutionEvent> = exec_sender.into();
    let (long_leg, short_leg) = insert_test_spread_legs(&instrument_provider);
    let fill = create_test_held_spread_fill(client_order_id, spread.id, 2);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, spread.id),
    );

    InteractiveBrokersExecutionClient::hold_spread_fill(
        &orders,
        order_id,
        fill.clone(),
        &exec_sender,
    )
    .unwrap();
    InteractiveBrokersExecutionClient::record_spread_leg_fill(
        &orders,
        order_id,
        long_leg,
        2.0,
        &exec_sender,
    )
    .unwrap();
    InteractiveBrokersExecutionClient::record_spread_leg_fill(
        &orders,
        order_id,
        short_leg,
        1.0,
        &exec_sender,
    )
    .unwrap();
    let held_after_partial_leg = exec_receiver.try_recv().is_err();
    InteractiveBrokersExecutionClient::record_spread_leg_fill(
        &orders,
        order_id,
        short_leg,
        1.0,
        &exec_sender,
    )
    .unwrap();

    assert!(held_after_partial_leg);
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Filled(released)) if released == fill
    ));
    let state = orders.lock().unwrap();
    let held = &state.order(order_id).unwrap().spread_fills_held;
    assert!(held.fills.is_empty());
    assert!(held.leg_quantities.is_empty());
}

#[tokio::test(start_paused = true)]
async fn test_spread_fill_without_legs_is_flushed_after_timeout() {
    let instrument_provider = create_test_instrument_provider();
    let spread = create_test_option_spread();
    let order_id = 7009;
    let client_order_id = ClientOrderId::from("O-MISSING-LEGS");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let exec_sender: EventSender<ExecutionEvent> = exec_sender.into();
    insert_test_spread_legs(&instrument_provider);
    let fill = create_test_held_spread_fill(client_order_id, spread.id, 1);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, spread.id),
    );

    InteractiveBrokersExecutionClient::hold_spread_fill(
        &orders,
        order_id,
        fill.clone(),
        &exec_sender,
    )
    .unwrap();
    tokio::time::advance(Duration::from_millis(4_999)).await;
    InteractiveBrokersExecutionClient::flush_spread_fills_without_legs(&orders, &exec_sender)
        .unwrap();
    let held_before_timeout = exec_receiver.try_recv().is_err();
    tokio::time::advance(Duration::from_millis(1)).await;
    InteractiveBrokersExecutionClient::flush_spread_fills_without_legs(&orders, &exec_sender)
        .unwrap();

    assert!(held_before_timeout);
    assert!(matches!(
        exec_receiver.try_recv().unwrap(),
        ExecutionEvent::Order(OrderEventAny::Filled(released)) if released == fill
    ));
    assert!(exec_receiver.try_recv().is_err());
}

// Inserts the `SPY C400` and `SPY C410` legs of the test spread under contract IDs 12345 and
// 67890, returning their instrument IDs
fn insert_test_spread_legs(
    instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
) -> (InstrumentId, InstrumentId) {
    let mut long_leg = equity_aapl();
    long_leg.id = create_test_leg_instrument();
    let mut short_leg = equity_aapl();
    short_leg.id = InstrumentId::new(Symbol::from("SPY C410"), Venue::from("SMART"));
    let ids = (long_leg.id, short_leg.id);
    instrument_provider.insert_test_instrument(InstrumentAny::from(long_leg), 12345, 1);
    instrument_provider.insert_test_instrument(InstrumentAny::from(short_leg), 67890, 1);
    ids
}

// IB's order for a filled combo: the combo execution without a commission report, then each
// leg execution followed by its commission report
fn create_test_combo_executions(
    order_id: i32,
    execution_prefix: &str,
    quantity: f64,
) -> Vec<OrderUpdate> {
    let mut combo = create_test_execution_data(
        order_id,
        &format!("{execution_prefix}.01"),
        quantity,
        2.25,
        "BOT",
    );
    combo.contract.contract_id = 54321;
    combo.contract.security_type = SecurityType::Spread;
    combo.contract.combo_legs = create_test_bag_execution_data(order_id, "unused")
        .contract
        .combo_legs;
    combo.execution.order_reference.clear();
    let mut short_leg = create_test_execution_data(
        order_id,
        &format!("{execution_prefix}.02"),
        quantity,
        1.25,
        "SLD",
    );
    short_leg.contract.contract_id = 67890;
    short_leg.contract.local_symbol = String::from("SPY C410");
    short_leg.execution.order_reference.clear();
    let mut long_leg = create_test_execution_data(
        order_id,
        &format!("{execution_prefix}.03"),
        quantity,
        3.50,
        "BOT",
    );
    long_leg.execution.order_reference.clear();

    let commission = |execution_id: String| {
        OrderUpdate::CommissionReport(CommissionReport {
            execution_id,
            commission: 0.80,
            currency: String::from("USD"),
            realized_pnl: None,
            yields: None,
            yield_redemption_date: String::new(),
        })
    };

    vec![
        OrderUpdate::ExecutionData(combo),
        OrderUpdate::ExecutionData(short_leg.clone()),
        commission(short_leg.execution.execution_id),
        OrderUpdate::ExecutionData(long_leg.clone()),
        commission(long_leg.execution.execution_id),
    ]
}

fn create_test_held_spread_fill(
    client_order_id: ClientOrderId,
    spread_instrument_id: InstrumentId,
    quantity: u64,
) -> OrderFilled {
    OrderFilled::new(
        TraderId::from("TRADER-001"),
        StrategyId::from("STRATEGY-001"),
        spread_instrument_id,
        client_order_id,
        VenueOrderId::from("PERM-1"),
        AccountId::from("IB-001"),
        TradeId::from("exec-combo"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from(quantity),
        Price::from("2.25"),
        Currency::USD(),
        LiquiditySide::NoLiquiditySide,
        UUID4::new(),
        UnixNanos::new(1),
        UnixNanos::new(2),
        false,
        None,
        Some(Money::from("0.00 USD")),
        None,
        None,
    )
}

async fn run_order_update_stream(
    updates: Vec<OrderUpdate>,
    orders: &OrderTracker,
    instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
    exec_sender: &tokio::sync::mpsc::UnboundedSender<ExecutionEvent>,
    commission_cache: &Arc<Mutex<CommissionCache>>,
    pending_execution_cache: &Arc<Mutex<PendingExecutionCache>>,
) {
    let (update_sender, update_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(update_receiver);

    for update in updates {
        update_sender.send(Ok(update)).unwrap();
    }

    drop(update_sender);

    InteractiveBrokersExecutionClient::process_order_update_stream(
        &mut subscription,
        orders,
        instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        commission_cache,
        pending_execution_cache,
        &create_position_tracker(),
        None,
    )
    .await;
}

#[tokio::test]
async fn test_process_order_update_stream_preserves_execution_reference_without_changing_routes() {
    let instrument_provider = create_test_instrument_provider();
    let equity = equity_aapl();
    let order_id = 7004;
    let contract_id = 12346;
    let client_order_id = ClientOrderId::from("O-STREAM-EXEC-REF");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let (update_sender, update_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(update_receiver);

    let instrument_id = equity.id();
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), contract_id, 1);

    let mut exec_data = create_test_execution_data(order_id, "exec-stream-002", 100.0, 50.0, "BOT");
    exec_data.contract.contract_id = contract_id;
    exec_data.contract.security_type = SecurityType::Stock;
    exec_data.contract.symbol = IBSymbol::from("AAPL");
    exec_data.contract.exchange = Exchange::from("SMART");
    exec_data.contract.currency = IBCurrency::from("USD");
    exec_data.execution.order_reference = client_order_id.to_string();
    exec_data.execution.perm_id = 90210;

    update_sender
        .send(Ok(OrderUpdate::ExecutionData(exec_data)))
        .unwrap();
    update_sender
        .send(Ok(OrderUpdate::CommissionReport(CommissionReport {
            execution_id: String::from("exec-stream-002"),
            commission: 1.25,
            currency: String::from("USD"),
            realized_pnl: None,
            yields: None,
            yield_redemption_date: String::new(),
        })))
        .unwrap();

    drop(update_sender);

    InteractiveBrokersExecutionClient::process_order_update_stream(
        &mut subscription,
        &orders,
        &instrument_provider,
        &exec_sender.clone().into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &create_position_tracker(),
        None,
    )
    .await;

    let fill_event = exec_receiver.try_recv().unwrap();
    match fill_event {
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
            assert_eq!(fill.client_order_id, Some(client_order_id));
            assert_eq!(fill.instrument_id, instrument_id);
            assert_eq!(fill.account_id, AccountId::from("IB-001"));
            assert_eq!(fill.venue_order_id, VenueOrderId::from("PERM-90210"));
            assert_eq!(fill.trade_id, TradeId::from("exec-stream-002"));
            assert_eq!(fill.order_side, OrderSide::Buy);
            assert_eq!(fill.last_qty, Quantity::from(100));
            assert_eq!(fill.last_px, Price::from("50.00"));
            assert_eq!(fill.commission, Money::from("1.25 USD"));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    let state = orders.lock().unwrap();
    assert_eq!(state.venue_order_id_map.get(&order_id), None);
    assert_eq!(state.order_id_map.get(&client_order_id), None);
}

#[rstest]
fn test_get_leg_position_edge_cases() {
    // Test with single component (no spread)
    let spread_id = InstrumentId::new(Symbol::from("SPY C400"), Venue::from("SMART"));
    let leg_id = InstrumentId::new(Symbol::from("SPY C400"), Venue::from("SMART"));
    let result = InteractiveBrokersExecutionClient::get_leg_position(&spread_id, &leg_id);
    assert_eq!(result, 0); // Should fallback to 0

    // Test with invalid format
    let spread_id = InstrumentId::new(Symbol::from("INVALID_FORMAT"), Venue::from("SMART"));
    let leg_id = InstrumentId::new(Symbol::from("SPY C400"), Venue::from("SMART"));
    let result = InteractiveBrokersExecutionClient::get_leg_position(&spread_id, &leg_id);
    assert_eq!(result, 0); // Should fallback to 0
}

#[rstest]
fn test_get_leg_position_three_leg_spread() {
    let spread_id = InstrumentId::new(
        Symbol::from("(1)LEG1___((1))LEG2___((2))LEG3"),
        Venue::from("SMART"),
    );

    // Test first leg
    let leg_id1 = InstrumentId::new(Symbol::from("LEG1"), Venue::from("SMART"));
    let result = InteractiveBrokersExecutionClient::get_leg_position(&spread_id, &leg_id1);
    assert_eq!(result, 0);

    // Test second leg
    let leg_id2 = InstrumentId::new(Symbol::from("LEG2"), Venue::from("SMART"));
    let result = InteractiveBrokersExecutionClient::get_leg_position(&spread_id, &leg_id2);
    assert_eq!(result, 1);

    // Test third leg
    let leg_id3 = InstrumentId::new(Symbol::from("LEG3"), Venue::from("SMART"));
    let result = InteractiveBrokersExecutionClient::get_leg_position(&spread_id, &leg_id3);
    assert_eq!(result, 2);
}

#[rstest]
#[case(1, 22, vec![(101, 11), (202, 22)], vec![])]
#[case(1, 11, vec![], vec![101, 202])]
#[case(9, 22, vec![(101, 11)], vec![202])]
fn duplicate_orders_cancel_only_unique_owned_routes(
    #[case] sibling_client: i32,
    #[case] sibling_raw_id: i32,
    #[case] expected_routes: Vec<(i64, i32)>,
    #[case] expected_unresolved: Vec<i64>,
) {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let parent_id = ClientOrderId::from("O-PRIMARY");
    let mut parent = create_tracked_order_context(parent_id, create_test_stock_instrument());
    parent.perm_id = 101;
    insert_tracked_order(&orders, 11, parent.clone());
    let mut primary = create_test_open_order(11, "Submitted", parent_id.as_str());
    primary.order.perm_id = 101;
    let mut sibling = create_test_open_order(sibling_raw_id, "Submitted", parent_id.as_str());
    sibling.order.client_id = sibling_client;
    sibling.order.perm_id = 202;
    let mut state = orders.lock().unwrap();
    state.record_incarnation(
        11,
        &parent,
        AccountId::from("IB-001"),
        101,
        Some(&primary),
        false,
    );
    state.record_incarnation(
        11,
        &parent,
        AccountId::from("IB-001"),
        202,
        Some(&sibling),
        false,
    );
    assert_eq!(
        state.group_cancel_routes(parent_id, None),
        (expected_routes, expected_unresolved)
    );
}

#[rstest]
fn binding_notification_resolves_a_duplicate_order_route() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let parent_id = ClientOrderId::from("O-PRIMARY");
    let mut parent = create_tracked_order_context(parent_id, create_test_stock_instrument());
    parent.perm_id = 101;
    let mut data = create_test_open_order(11, "Submitted", parent_id.as_str());
    data.order.perm_id = 101;
    let mut state = orders.lock().unwrap();
    state.record_incarnation(
        11,
        &parent,
        AccountId::from("IB-001"),
        101,
        Some(&data),
        false,
    );
    data.order.perm_id = 202;
    state.record_incarnation(
        11,
        &parent,
        AccountId::from("IB-001"),
        202,
        Some(&data),
        false,
    );
    assert_eq!(
        state.group_cancel_routes(parent_id, None),
        (vec![], vec![101, 202])
    );
    state.observe_order_binding(&ibapi::orders::OrderBound {
        perm_id: 202,
        client_id: NATIVE_CLIENT_ID,
        order_id: 22,
    });

    assert_eq!(
        state.group_cancel_routes(parent_id, None),
        (vec![(101, 11), (202, 22)], vec![])
    );
}

#[rstest]
fn open_order_data_backfills_unset_tracked_perm_id() {
    let order_id = 7403;
    let client_order_id = ClientOrderId::from("O-OPEN-PERM");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    insert_tracked_order(
        &orders,
        order_id,
        create_tracked_order_context(client_order_id, create_test_stock_instrument()),
    );
    let mut data = create_test_open_order(order_id, "Submitted", client_order_id.as_str());
    data.order.perm_id = 8802;

    let mut state = orders.lock().unwrap();
    state
        .observe_order_data(&data, AccountId::from("IB-001"), false)
        .unwrap();

    assert_eq!(state.order(order_id).unwrap().perm_id, 8802);
}

#[rstest]
#[case::unsided(None, vec![(101, 11), (202, 22), (303, 33)])]
#[case::buy(Some(OrderSide::Buy), vec![(101, 11)])]
#[case::sell(Some(OrderSide::Sell), vec![(303, 33)])]
fn group_cancel_routes_skip_members_off_the_requested_side(
    #[case] order_side: Option<OrderSide>,
    #[case] expected_routes: Vec<(i64, i32)>,
) {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let parent_id = ClientOrderId::from("O-PRIMARY");
    let mut parent = create_tracked_order_context(parent_id, create_test_stock_instrument());
    parent.perm_id = 101;
    let mut primary = create_test_open_order(11, "Submitted", parent_id.as_str());
    primary.order.perm_id = 101;
    primary.order.action = ibapi::orders::Action::Buy;
    let mut sell = create_test_open_order(33, "Submitted", parent_id.as_str());
    sell.order.perm_id = 303;
    sell.order.action = ibapi::orders::Action::Sell;
    let account_id = AccountId::from("IB-001");
    let mut state = orders.lock().unwrap();
    state.record_incarnation(11, &parent, account_id, 101, Some(&primary), false);
    // Bound without order data, so its broker side is unknown
    state.record_incarnation(11, &parent, account_id, 202, None, false);
    state.observe_order_binding(&ibapi::orders::OrderBound {
        perm_id: 202,
        client_id: NATIVE_CLIENT_ID,
        order_id: 22,
    });

    state.record_incarnation(11, &parent, account_id, 303, Some(&sell), false);

    assert_eq!(
        state.group_cancel_routes(parent_id, order_side),
        (expected_routes, vec![])
    );
}

#[rstest]
fn conflicting_routes_for_one_permanent_id_remain_unresolved() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let parent_id = ClientOrderId::from("O-PRIMARY");
    let mut parent = create_tracked_order_context(parent_id, create_test_stock_instrument());
    parent.perm_id = 101;
    let mut data = create_test_open_order(11, "Submitted", parent_id.as_str());
    data.order.perm_id = 101;
    let mut state = orders.lock().unwrap();
    state.record_incarnation(
        11,
        &parent,
        AccountId::from("IB-001"),
        101,
        Some(&data),
        false,
    );
    data.order_id = 22;
    state.record_incarnation(
        11,
        &parent,
        AccountId::from("IB-001"),
        101,
        Some(&data),
        false,
    );
    assert_eq!(
        state.group_cancel_routes(parent_id, None),
        (vec![], vec![101])
    );
}

#[rstest]
fn callback_identity_does_not_alias_another_api_clients_raw_id() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let id = ClientOrderId::from("O-PRIMARY");
    let mut parent = create_tracked_order_context(id, create_test_stock_instrument());
    parent.perm_id = 101;
    insert_tracked_order(&orders, 11, parent);
    let state = orders.lock().unwrap();
    assert!(matches!(
        state.correlate(9, 11, 202, "").unwrap(),
        OrderCorrelation::Untracked {
            client_order_id: None
        }
    ));
    assert!(state.correlate(1, 11, 101, "ANOTHER-ORDER").is_err());

    let OrderCorrelation::Tracked { order_id, context } =
        state.correlate(9, 77, 101, id.as_str()).unwrap()
    else {
        panic!("known permanent ID must retain its original context");
    };

    assert_eq!(
        (order_id, context.client_order_id, context.perm_id),
        (11, id, 101)
    );
    assert_eq!(state.order_id_map.get(&id), Some(&11));
}

#[rstest]
#[case(OrderStatusKind::Submitted)]
#[case(OrderStatusKind::Cancelled)]
fn late_sibling_status_does_not_reopen_a_filled_order(#[case] late: OrderStatusKind) {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let id = ClientOrderId::from("O-PRIMARY");
    let mut parent = create_tracked_order_context(id, create_test_stock_instrument());
    parent.perm_id = 101;
    let mut data = create_test_open_order(22, "Filled", id.as_str());
    data.order.perm_id = 202;
    data.order.filled_quantity = 2.0;
    let mut state = orders.lock().unwrap();
    state.record_incarnation(
        11,
        &parent,
        AccountId::from("IB-001"),
        202,
        Some(&data),
        true,
    );

    let status = IBOrderStatus {
        order_id: 22,
        perm_id: 202,
        client_id: NATIVE_CLIENT_ID,
        status: late,
        filled: 0.0,
        ..Default::default()
    };

    let (_, snapshot) = state.observe_incarnation_status(&status).unwrap();
    assert_eq!(snapshot.order_state.status, OrderStatusKind::Filled);
    assert_eq!(snapshot.order.filled_quantity, 2.0);
}

#[rstest]
fn cancel_all_includes_working_siblings_after_the_parent_closes() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let id = ClientOrderId::from("O-PRIMARY");
    let instrument_id = create_test_stock_instrument();
    let account_id = AccountId::from("IB-001");
    let mut parent = create_tracked_order_context(id, instrument_id);
    parent.perm_id = 101;
    let mut original = create_test_open_order(11, "Cancelled", id.as_str());
    original.order.perm_id = 101;
    let mut sibling = create_test_open_order(22, "Submitted", id.as_str());
    sibling.order.perm_id = 202;
    let mut state = orders.lock().unwrap();
    state.record_incarnation(11, &parent, account_id, 101, Some(&original), true);
    state.record_incarnation(11, &parent, account_id, 202, Some(&sibling), false);
    assert!(state.active_orders.is_empty());
    assert_eq!(
        state
            .group_cancel_candidates(instrument_id, account_id, None)
            .collect::<Vec<_>>(),
        vec![id]
    );
    assert_eq!(
        state
            .group_cancel_candidates(InstrumentId::from("MSFT.SMART"), account_id, None)
            .count(),
        0
    );
    assert_eq!(
        state
            .group_cancel_candidates(instrument_id, AccountId::from("IB-002"), None)
            .count(),
        0
    );
    state.observe_incarnation_status(&IBOrderStatus {
        order_id: 22,
        perm_id: 202,
        client_id: NATIVE_CLIENT_ID,
        status: OrderStatusKind::Cancelled,
        ..Default::default()
    });

    assert_eq!(
        state
            .group_cancel_candidates(instrument_id, account_id, None)
            .count(),
        0
    );
}

#[rstest]
fn completed_duplicate_group_removes_only_its_child_routes() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let parent_id = ClientOrderId::from("O-PRIMARY");
    let account_id = AccountId::from("IB-001");
    let child_id = ClientOrderId::from("DUP-6:IB-001:PERM-202");
    let mut parent = create_tracked_order_context(parent_id, create_test_stock_instrument());
    parent.perm_id = 101;
    insert_tracked_order(&orders, 11, parent.clone());
    let mut child = parent.clone();
    child.client_order_id = child_id;
    child.perm_id = 202;
    insert_tracked_order(&orders, 22, child);
    let mut original = create_test_open_order(11, "Cancelled", parent_id.as_str());
    original.order.perm_id = 101;
    let mut sibling = create_test_open_order(22, "Cancelled", parent_id.as_str());
    sibling.order.perm_id = 202;
    let mut state = orders.lock().unwrap();
    state.record_incarnation(11, &parent, account_id, 101, Some(&original), true);
    state.record_incarnation(11, &parent, account_id, 202, Some(&sibling), true);
    state.archive_finished_groups();
    assert_eq!(state.order_id_map.get(&parent_id), Some(&11));
    assert_eq!(state.venue_order_id_map.get(&11), Some(&parent_id));
    assert_eq!(state.order_id_map.get(&child_id), None);
    assert_eq!(state.venue_order_id_map.get(&22), None);
    assert!(!state.active_orders.contains_key(&22));
    assert_eq!(
        state.terminal_orders.get(&22).unwrap().client_order_id,
        child_id
    );
    assert!(state.groups.is_empty());
    assert!(state.group_history.contains_key(&parent_id));
}

#[tokio::test]
async fn duplicate_execution_reports_under_its_own_client_order_id() {
    let instrument_provider = create_test_instrument_provider();
    let equity = equity_aapl();
    let instrument_id = equity.id();
    let contract_id = 12346;
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), contract_id, 1);
    let parent_id = ClientOrderId::from("O-PRIMARY");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let mut parent = create_tracked_order_context(parent_id, instrument_id);
    parent.perm_id = 101;
    insert_tracked_order(&orders, 7005, parent);
    let mut exec_data = create_test_execution_data(7005, "exec-dup-001", 2.0, 50.0, "SLD");
    exec_data.contract.contract_id = contract_id;
    exec_data.contract.security_type = SecurityType::Stock;
    exec_data.execution.order_reference = parent_id.to_string();
    exec_data.execution.perm_id = 202;
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    commission_cache
        .lock()
        .insert(String::from("exec-dup-001"), (0.5, String::from("USD")));
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();

    InteractiveBrokersExecutionClient::handle_execution_data(
        &exec_data,
        &orders,
        &instrument_provider,
        &exec_sender.into(),
        UnixNanos::new(31),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        None,
        &create_position_tracker(),
        None,
    )
    .await
    .unwrap();

    let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = exec_receiver.try_recv().unwrap()
    else {
        panic!("expected a fill report");
    };

    assert_eq!(
        fill.client_order_id,
        Some(ClientOrderId::from("DUP-6:IB-001:PERM-202"))
    );
    assert_eq!(fill.venue_order_id, VenueOrderId::from("PERM-202"));
    assert_eq!(fill.trade_id, TradeId::from("exec-dup-001"));
    assert_eq!(fill.order_side, OrderSide::Sell);
    assert_eq!(fill.last_qty, Quantity::from(2));
    assert!(exec_receiver.try_recv().is_err());
}

#[tokio::test]
async fn duplicate_status_reports_under_its_own_client_order_id() {
    let instrument_provider = create_test_instrument_provider();
    let equity = equity_aapl();
    let instrument_id = equity.id();
    instrument_provider.insert_test_instrument(InstrumentAny::from(equity), 12345, 1);
    let parent_id = ClientOrderId::from("O-PRIMARY");
    let account_id = AccountId::from("IB-001");
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let mut parent = create_tracked_order_context(parent_id, instrument_id);
    parent.perm_id = 101;
    let mut sibling = create_test_open_order(22, "Submitted", parent_id.as_str());
    sibling.order.perm_id = 202;
    orders
        .lock()
        .unwrap()
        .record_incarnation(11, &parent, account_id, 202, Some(&sibling), false);
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();

    let status = IBOrderStatus {
        perm_id: 202,
        ..create_test_order_status(22, "Submitted")
    };

    InteractiveBrokersExecutionClient::handle_order_status(
        &status,
        &orders,
        &instrument_provider,
        &exec_sender.into(),
        UnixNanos::new(32),
        account_id,
        Ustr::from("001"),
        None,
    )
    .await
    .unwrap();

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = exec_receiver.try_recv().unwrap()
    else {
        panic!("expected an order status report");
    };

    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("DUP-6:IB-001:PERM-202"))
    );
    assert_eq!(report.venue_order_id, VenueOrderId::from("PERM-202"));
    assert_eq!(report.instrument_id, instrument_id);
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert!(exec_receiver.try_recv().is_err());
}

#[rstest]
fn duplicate_fills_stay_unresolved_until_their_executions_are_delivered() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let mut parent = create_tracked_order_context(
        ClientOrderId::from("O-PRIMARY"),
        create_test_stock_instrument(),
    );
    parent.perm_id = 101;
    let mut state = orders.lock().unwrap();
    state.record_incarnation(11, &parent, AccountId::from("IB-001"), 202, None, false);
    let before = (
        state.duplicate_fills_unresolved(202, 0.0),
        state.duplicate_fills_unresolved(202, 2.0),
    );

    state.observe_duplicate_fills_resolved(202, 2.0);

    assert_eq!(before, (false, true));
    assert!(!state.duplicate_fills_unresolved(202, 2.0));
    assert!(state.duplicate_fills_unresolved(202, 3.0));
    assert!(!state.duplicate_fills_unresolved(303, 3.0));
}

#[rstest]
fn held_fills_start_one_resolution_per_order() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let target = IbOrderSelector::PermId(202);

    let fill = |trade_id: &str| {
        FillReport::new(
            AccountId::from("IB-001"),
            create_test_stock_instrument(),
            VenueOrderId::from("PERM-202"),
            TradeId::from(trade_id),
            OrderSide::Buy,
            Quantity::from(1),
            Price::from("50.00"),
            Money::from("0.50 USD"),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::new(33),
            UnixNanos::new(34),
            None,
        )
    };

    let mut state = orders.lock().unwrap();

    let starts = [
        state.hold_fill(target, Some(fill("T-1"))),
        state.hold_fill(target, None),
        state.hold_fill(target, Some(fill("T-2"))),
        state.hold_fill(IbOrderSelector::PermId(303), None),
    ];

    let held: Vec<_> = state.fills_held[&target]
        .iter()
        .map(|fill| fill.trade_id)
        .collect();
    assert_eq!(starts, [true, false, false, true]);
    assert_eq!(held, vec![TradeId::from("T-1"), TradeId::from("T-2")]);
    assert!(state.fills_held[&IbOrderSelector::PermId(303)].is_empty());
}

#[rstest]
fn test_account_state_sender_delivers_from_worker_thread() {
    let (client, mut rx, _cache) = create_test_execution_client();
    let send_account_state = client.account_state_sender();
    let balances = vec![
        AccountBalance::from_total_and_free(
            Decimal::new(100_050, 2),
            Decimal::new(90025, 2),
            Currency::USD(),
        )
        .unwrap(),
    ];

    std::thread::spawn({
        let balances = balances.clone();
        move || send_account_state((balances, Vec::new(), None))
    })
    .join()
    .unwrap();

    match rx.try_recv().unwrap() {
        ExecutionEvent::Account(state) => {
            assert_eq!(state.account_id, AccountId::from("IB-001"));
            assert_eq!(state.balances, balances);
            assert!(state.is_reported);
        }
        other => panic!("expected account state, was {other:?}"),
    }
}

#[rstest]
fn test_account_state_carries_configured_base_currency() {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let core = ExecutionClientCore::new(
        TraderId::from("TESTER-001"),
        *IB_CLIENT_ID,
        *IB_VENUE,
        OmsType::Netting,
        AccountId::from("IB-001"),
        AccountType::Margin,
        Some(Currency::USD()),
        cache,
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    replace_exec_event_sender(tx);
    let client = InteractiveBrokersExecutionClient::new(
        core,
        InteractiveBrokersExecutionClientConfig {
            base_currency: Some(Currency::USD()),
            ..Default::default()
        },
        create_test_instrument_provider(),
    )
    .unwrap();
    let balances = vec![
        AccountBalance::from_total_and_free(
            Decimal::new(100_050, 2),
            Decimal::new(90025, 2),
            Currency::USD(),
        )
        .unwrap(),
    ];

    client.account_state_sender()((balances.clone(), Vec::new(), None));

    match rx.try_recv().unwrap() {
        ExecutionEvent::Account(state) => {
            assert_eq!(state.base_currency, Some(Currency::USD()));
            assert_eq!(state.balances, balances);
        }
        other => panic!("expected account state, was {other:?}"),
    }
}

#[rstest]
fn test_account_state_has_no_base_currency_by_default() {
    let (client, mut rx, _cache) = create_test_execution_client();
    let balances = vec![
        AccountBalance::from_total_and_free(
            Decimal::new(100_050, 2),
            Decimal::new(90025, 2),
            Currency::USD(),
        )
        .unwrap(),
    ];

    client.account_state_sender()((balances, Vec::new(), None));

    match rx.try_recv().unwrap() {
        ExecutionEvent::Account(state) => assert_eq!(state.base_currency, None),
        other => panic!("expected account state, was {other:?}"),
    }
}

#[rstest]
fn test_report_hooks_fall_back_to_inline_collection_while_disconnected() {
    let (client, _, _) = create_test_execution_client();

    let order_cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let orders_cmd = GenerateOrderStatusReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .open_only(false)
        .build()
        .unwrap();
    let fills_cmd = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    let positions_cmd = GeneratePositionStatusReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    assert!(
        client
            .generate_order_status_report_task(&order_cmd)
            .is_none()
    );
    assert!(
        client
            .generate_order_status_reports_task(&orders_cmd)
            .is_none()
    );
    assert!(client.generate_fill_reports_task(&fills_cmd).is_none());
    assert!(
        client
            .generate_position_status_reports_task(&positions_cmd)
            .is_none()
    );
}

#[rstest]
#[tokio::test]
async fn test_inline_reports_report_not_connected_while_disconnected() {
    let (client, _, _) = create_test_execution_client();
    let fills_cmd = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let error = client.generate_fill_reports(fills_cmd).await.unwrap_err();

    assert_eq!(error.to_string(), "IB client not connected");
}

fn create_test_position_report(
    instrument_id: InstrumentId,
    side: PositionSide,
    quantity: &str,
    avg_px_open: Decimal,
    ts: u64,
) -> PositionStatusReport {
    PositionStatusReport::new(
        AccountId::from("IB-DUR151935"),
        instrument_id,
        side,
        Quantity::from(quantity),
        UnixNanos::new(ts),
        UnixNanos::new(ts),
        None,
        None,
        Some(avg_px_open),
    )
}

#[rstest]
fn test_upsert_position_report_replaces_duplicate_for_same_instrument() {
    // IB resends the position set after a [2100] account-data notice while the positions
    // subscription is still open; the later report supersedes, it must not double the quantity
    let mnq = InstrumentId::new(Symbol::from("MNQZ6"), Venue::from("CME"));
    let btc = InstrumentId::new(Symbol::from("BTC/USD"), Venue::from("PAXOS"));
    let mut reports = Vec::new();

    let first =
        create_test_position_report(mnq, PositionSide::Short, "1", Decimal::new(2_450_025, 2), 1);
    let btc_report = create_test_position_report(
        btc,
        PositionSide::Long,
        "0.01",
        Decimal::new(8_750_000, 2),
        2,
    );
    let resent =
        create_test_position_report(mnq, PositionSide::Short, "1", Decimal::new(2_450_025, 2), 3);

    assert!(!IbReportClient::upsert_position_report(&mut reports, first));
    assert!(!IbReportClient::upsert_position_report(
        &mut reports,
        btc_report
    ));
    assert!(IbReportClient::upsert_position_report(
        &mut reports,
        resent.clone()
    ));

    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].instrument_id, mnq);
    assert_eq!(reports[0].ts_last, UnixNanos::new(3));
    assert_eq!(reports[0].signed_decimal_qty, resent.signed_decimal_qty);
    assert_eq!(reports[1].instrument_id, btc);

    let venue_total: Decimal = reports
        .iter()
        .filter(|report| report.instrument_id == mnq)
        .map(|report| report.signed_decimal_qty)
        .sum();
    assert_eq!(venue_total, Decimal::NEGATIVE_ONE);
}

#[rstest]
fn test_upsert_position_report_keeps_latest_quantity_for_changed_position() {
    let mnq = InstrumentId::new(Symbol::from("MNQZ6"), Venue::from("CME"));
    let mut reports = Vec::new();

    let stale =
        create_test_position_report(mnq, PositionSide::Short, "1", Decimal::new(2_450_025, 2), 1);
    let flat = create_test_position_report(mnq, PositionSide::Flat, "0", Decimal::ZERO, 2);

    IbReportClient::upsert_position_report(&mut reports, stale);
    assert!(IbReportClient::upsert_position_report(&mut reports, flat));

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].position_side, PositionSide::Flat);
    assert_eq!(reports[0].signed_decimal_qty, Decimal::ZERO);
}

fn create_test_commission_report(execution_id: &str, commission: f64) -> CommissionReport {
    CommissionReport {
        execution_id: execution_id.to_string(),
        commission,
        currency: String::from("USD"),
        realized_pnl: None,
        yields: None,
        yield_redemption_date: String::new(),
    }
}

const MES_CONTRACT_ID: i32 = 815_824_257;

// MESZ6 executions recorded from a paper TWS session on 2026-10-12: execution ID, time, side,
// shares, price, order ID, permanent ID, and commission in USD
const MES_SESSION_EXECUTIONS: [(&str, &str, &str, f64, f64, i32, i64, f64); 8] = [
    (
        "0000e1a7.6acc4ab7.01.01",
        "20261012 02:38:42 US/Central",
        "BOT",
        1.0,
        7880.75,
        1,
        1_560_507_249,
        0.61,
    ),
    (
        "0000e1a7.6acc4ac1.01.01",
        "20261012 02:38:55 US/Central",
        "BOT",
        2.0,
        7880.75,
        2,
        1_560_507_250,
        1.22,
    ),
    (
        "0000e1a7.6acc4ade.01.01",
        "20261012 02:39:11 US/Central",
        "SLD",
        1.0,
        7881.25,
        3,
        1_560_507_251,
        0.61,
    ),
    (
        "0000e1a7.6acc4b1a.01.01",
        "20261012 02:39:19 US/Central",
        "SLD",
        4.0,
        7882.5,
        4,
        1_560_507_253,
        2.44,
    ),
    (
        "0000e1a7.6acc4b4a.01.01",
        "20261012 02:39:41 US/Central",
        "BOT",
        2.0,
        7882.5,
        5,
        1_560_507_258,
        1.22,
    ),
    (
        "0000e1a7.6acc4b54.01.01",
        "20261012 02:39:57 US/Central",
        "SLD",
        1.0,
        7882.5,
        6,
        1_560_507_263,
        0.61,
    ),
    (
        "0000e1a7.6acc4b9d.01.01",
        "20261012 02:40:36 US/Central",
        "BOT",
        3.0,
        7881.25,
        7,
        1_560_507_269,
        1.83,
    ),
    (
        "0000e1a7.6acc4bd1.01.01",
        "20261012 02:42:00 US/Central",
        "BOT",
        1.0,
        7881.75,
        8,
        1_560_507_276,
        0.61,
    ),
];

fn create_test_mes_instrument() -> FuturesContract {
    FuturesContract::builder()
        .instrument_id(InstrumentId::from("MESZ6.CME"))
        .raw_symbol(Symbol::from("MESZ6"))
        .asset_class(AssetClass::Index)
        .exchange(Ustr::from("CME"))
        .underlying(Ustr::from("MES"))
        .activation_ns(UnixNanos::from(1_758_240_000_000_000_000))
        .expiration_ns(UnixNanos::from(1_797_638_400_000_000_000))
        .currency(Currency::USD())
        .price_precision(2)
        .price_increment(Price::from("0.25"))
        .multiplier(Quantity::from(5))
        .lot_size(Quantity::from(1))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap()
}

fn create_test_mes_execution_data(index: usize) -> ExecutionData {
    let (execution_id, time, side, shares, price, order_id, perm_id, _) =
        MES_SESSION_EXECUTIONS[index];
    let contract = Contract {
        contract_id: MES_CONTRACT_ID,
        symbol: IBSymbol::from("MES"),
        security_type: SecurityType::Future,
        last_trade_date_or_contract_month: String::from("20261218"),
        multiplier: String::from("5"),
        exchange: Exchange::from("CME"),
        currency: IBCurrency::from("USD"),
        local_symbol: String::from("MESZ6"),
        trading_class: String::from("MES"),
        ..Default::default()
    };
    let execution = Execution {
        execution_id: execution_id.to_string(),
        order_id,
        time: time.to_string(),
        side: if side == "BOT" {
            ExecutionSide::Bought
        } else {
            ExecutionSide::Sold
        },
        shares,
        price,
        perm_id,
        client_id: 187,
        liquidation: 0,
        account_number: String::from("DU187075"),
        exchange: String::from("CME"),
        cumulative_quantity: shares,
        average_price: price,
        order_reference: String::new(),
        ev_rule: String::new(),
        ev_multiplier: None,
        model_code: String::new(),
        last_liquidity: Liquidity::AddedLiquidity,
        pending_price_revision: false,
        submitter: String::new(),
    };

    ExecutionData {
        request_id: 0,
        contract,
        execution,
    }
}

fn create_test_fills_cmd() -> GenerateFillReports {
    GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap()
}

// Feeds the first `count` recorded MES executions, each followed by its commission report as
// IB delivers them, and returns the collected evidence
fn collect_mes_session(
    context: &IbReportContext,
    count: usize,
    exec_data_for: impl Fn(usize) -> ExecutionData,
) -> FillEvidence {
    let cmd = create_test_fills_cmd();
    let mut collector = FillReportCollector::new(context, &cmd, UnixNanos::default());

    for (index, (execution_id, .., commission)) in
        MES_SESSION_EXECUTIONS.iter().take(count).enumerate()
    {
        collector.push(Ok(Executions::ExecutionData(exec_data_for(index))));
        collector.push(Ok(Executions::CommissionReport(
            create_test_commission_report(execution_id, *commission),
        )));
    }

    let (evidence, combo_executions) = collector.finish();
    assert!(combo_executions.is_empty());
    evidence
}

fn create_test_mes_position_report(
    client: &InteractiveBrokersExecutionClient,
    side: PositionSide,
    quantity: u64,
    average_cost: f64,
) -> PositionStatusReport {
    let instrument = InstrumentAny::from(create_test_mes_instrument());
    let avg_px_open = IbReportContext::position_avg_px_open(&instrument, average_cost);

    PositionStatusReport::new(
        client.core.account_id,
        instrument.id(),
        side,
        Quantity::from(quantity),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
        None,
        avg_px_open,
    )
}

#[rstest]
// IB reports a magnified future's average cost as the price in the contract's currency times the
// multiplier, so the price magnifier takes no part in it
#[case::feeder_cattle(144_975.0, "2.8995")]
#[case::no_cost(0.0, "")]
fn test_position_avg_px_open_removes_the_multiplier_only(
    #[case] average_cost: f64,
    #[case] expected: &str,
) {
    let instrument = InstrumentAny::from(
        FuturesContract::builder()
            .instrument_id(InstrumentId::from("GFZ6.CME"))
            .raw_symbol(Symbol::from("GFZ6"))
            .asset_class(AssetClass::Commodity)
            .exchange(Ustr::from("CME"))
            .underlying(Ustr::from("GF"))
            .activation_ns(UnixNanos::from(1_758_240_000_000_000_000))
            .expiration_ns(UnixNanos::from(1_797_638_400_000_000_000))
            .currency(Currency::USD())
            .price_precision(4)
            .price_increment(Price::from("0.0001"))
            .multiplier(Quantity::from(50_000))
            .lot_size(Quantity::from(1))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    );

    let avg_px_open = IbReportContext::position_avg_px_open(&instrument, average_cost);

    assert_eq!(avg_px_open, Decimal::from_str(expected).ok());
}

#[rstest]
// Each case replays the session up to a step and checks the position IB reported after it:
// IB's avgCost adds the opening commissions to a long, subtracts them from a short, keeps them
// through a reduction, and leaves them out of a lot opened by a flip
#[case::opened_from_flat(1, PositionSide::Long, 1, 39_404.36, "7880.87", dec!(7880.75))]
#[case::added(2, PositionSide::Long, 3, 39_404.36, "7880.87", dec!(7880.75))]
#[case::reduced(3, PositionSide::Long, 2, 39_404.36, "7880.87", dec!(7880.75))]
#[case::flipped_short(4, PositionSide::Short, 2, 39_412.5, "7882.50", dec!(7882.50))]
#[case::short_from_flat(6, PositionSide::Short, 1, 39_411.89, "7882.38", dec!(7882.50))]
#[case::flipped_long(7, PositionSide::Long, 2, 39_406.25, "7881.25", dec!(7881.25))]
#[case::added_after_flip(
    8,
    PositionSide::Long,
    3,
    39_407.286_666_666_66,
    "7881.46",
    (dec!(7881.25) * dec!(2) + dec!(7881.75)) / dec!(3)
)]
fn test_fill_position_avg_px_from_recorded_mes_session(
    #[case] count: usize,
    #[case] side: PositionSide,
    #[case] quantity: u64,
    #[case] average_cost: f64,
    #[case] venue_avg_px: &str,
    #[case] expected: Decimal,
) {
    let (client, _, _) = create_test_execution_client();
    client.instrument_provider.insert_test_instrument(
        InstrumentAny::from(create_test_mes_instrument()),
        MES_CONTRACT_ID,
        1,
    );
    let context = report_context(&client);
    let evidence = collect_mes_session(&context, count, create_test_mes_execution_data);
    let mut position_reports = vec![create_test_mes_position_report(
        &client,
        side,
        quantity,
        average_cost,
    )];

    assert_eq!(
        position_reports[0].avg_px_open,
        Some(Decimal::from_str(venue_avg_px).unwrap())
    );

    parse::fill_position_avg_px_from_fills(
        &mut position_reports,
        &evidence,
        &client.instrument_provider,
    );

    assert_eq!(evidence.reports.len(), count);
    assert_eq!(position_reports[0].avg_px_open, Some(expected));
}

#[rstest]
fn test_fill_position_avg_px_keeps_venue_average_when_an_execution_fails_to_parse() {
    let (client, _, _) = create_test_execution_client();
    client.instrument_provider.insert_test_instrument(
        InstrumentAny::from(create_test_mes_instrument()),
        MES_CONTRACT_ID,
        1,
    );
    let context = report_context(&client);
    let evidence = collect_mes_session(&context, 8, |index| {
        let mut exec_data = create_test_mes_execution_data(index);
        if index == 5 {
            exec_data.execution.time = String::from("not a time");
        }
        exec_data
    });
    let mut position_reports = vec![create_test_mes_position_report(
        &client,
        PositionSide::Long,
        3,
        39_407.286_666_666_66,
    )];

    parse::fill_position_avg_px_from_fills(
        &mut position_reports,
        &evidence,
        &client.instrument_provider,
    );

    assert_eq!(evidence.reports.len(), 7);
    assert!(
        evidence
            .reports
            .iter()
            .all(|report| report.trade_id != TradeId::from("0000e1a7.6acc4b54.01.01"))
    );
    assert!(!evidence.missing_all);
    assert_eq!(
        evidence.missing_instruments,
        AHashSet::from([InstrumentId::from("MESZ6.CME")])
    );
    assert_eq!(
        position_reports[0].avg_px_open,
        Some(Decimal::from_str("7881.46").unwrap())
    );
}

#[rstest]
fn test_fill_report_collector_marks_all_missing_on_stream_error() {
    let (client, _, _) = create_test_execution_client();
    let context = report_context(&client);
    let cmd = create_test_fills_cmd();
    let mut collector = FillReportCollector::new(&context, &cmd, UnixNanos::default());

    collector.push(Err(ibapi::Error::ConnectionReset));
    let (evidence, _) = collector.finish();

    assert!(evidence.reports.is_empty());
    assert!(evidence.missing_all);
    assert!(evidence.missing_instruments.is_empty());
}

#[rstest]
fn test_fill_report_collector_marks_all_missing_on_commission_without_execution() {
    let (client, _, _) = create_test_execution_client();
    let context = report_context(&client);
    let cmd = create_test_fills_cmd();
    let mut collector = FillReportCollector::new(&context, &cmd, UnixNanos::default());

    collector.push(Ok(Executions::CommissionReport(
        create_test_commission_report("exec-unseen-001", 0.61),
    )));
    let (evidence, _) = collector.finish();

    assert!(evidence.reports.is_empty());
    assert!(evidence.missing_all);
    assert!(evidence.missing_instruments.is_empty());
}

#[rstest]
fn test_fill_report_collector_marks_instrument_missing_when_not_cached() {
    let (client, _, _) = create_test_execution_client();
    let context = report_context(&client);
    let cmd = create_test_fills_cmd();
    let mut collector = FillReportCollector::new(&context, &cmd, UnixNanos::default());

    collector.push(Ok(Executions::ExecutionData(
        create_test_mes_execution_data(0),
    )));
    collector.push(Ok(Executions::CommissionReport(
        create_test_commission_report(MES_SESSION_EXECUTIONS[0].0, 0.61),
    )));
    let (evidence, _) = collector.finish();

    assert!(evidence.reports.is_empty());
    assert!(!evidence.missing_all);
    assert_eq!(
        evidence.missing_instruments,
        AHashSet::from([InstrumentId::from("MESZ26.CME")])
    );
}

#[rstest]
#[case::missing(false)]
#[case::pending_sentinel(true)]
fn test_fill_report_collector_marks_instrument_missing_on_execution_without_commission(
    #[case] sentinel: bool,
) {
    let (client, _, _) = create_test_execution_client();
    client.instrument_provider.insert_test_instrument(
        InstrumentAny::from(create_test_mes_instrument()),
        MES_CONTRACT_ID,
        1,
    );
    client.instrument_provider.insert_test_instrument(
        InstrumentAny::from(equity_aapl()),
        265_598,
        1,
    );
    let context = report_context(&client);
    let cmd = create_test_fills_cmd();
    let mut collector = FillReportCollector::new(&context, &cmd, UnixNanos::default());

    collector.push(Ok(Executions::ExecutionData(
        create_test_mes_execution_data(0),
    )));

    if sentinel {
        let report =
            create_test_commission_report(MES_SESSION_EXECUTIONS[0].0, parse::PENDING_COMMISSION);
        collector.push(Ok(Executions::CommissionReport(report)));
    }

    collector.push(Ok(Executions::ExecutionData(
        create_test_stock_execution_data(0, 123, "exec-aapl-001"),
    )));
    collector.push(Ok(Executions::CommissionReport(
        create_test_commission_report("exec-aapl-001", 1.25),
    )));
    let (evidence, _) = collector.finish();

    // The other instrument keeps its fill
    assert_eq!(
        evidence
            .reports
            .iter()
            .map(|report| report.trade_id)
            .collect::<Vec<_>>(),
        vec![TradeId::from("exec-aapl-001")]
    );
    assert!(!evidence.missing_all);
    assert_eq!(
        evidence.missing_instruments,
        AHashSet::from([InstrumentId::from("MESZ6.CME")])
    );
    assert_eq!(
        evidence.missing_commissions,
        vec![MissingCommission {
            execution_id: MES_SESSION_EXECUTIONS[0].0.to_string(),
            venue_order_id: VenueOrderId::from("PERM-1560507249"),
        }]
    );
}

// An execution missing its commission counts only when the request would have reported its fill
#[rstest]
#[case::unfiltered(None, None, None, true)]
#[case::same_instrument(Some("MESZ6.CME"), None, None, true)]
#[case::other_instrument(Some("AAPL.XNAS"), None, None, false)]
#[case::same_order(None, Some("PERM-1560507249"), None, true)]
#[case::other_order(None, Some("PERM-1"), None, false)]
#[case::before_end(None, None, Some("20261012 02:38:42 US/Central"), true)]
#[case::after_end(None, None, Some("20261012 02:38:41 US/Central"), false)]
fn test_fill_report_collector_records_missing_commission_only_in_scope(
    #[case] instrument_id: Option<&str>,
    #[case] venue_order_id: Option<&str>,
    #[case] end: Option<&str>,
    #[case] recorded: bool,
) {
    let (client, _, _) = create_test_execution_client();
    client.instrument_provider.insert_test_instrument(
        InstrumentAny::from(create_test_mes_instrument()),
        MES_CONTRACT_ID,
        1,
    );
    let context = report_context(&client);
    let cmd = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .instrument_id(instrument_id.map(InstrumentId::from))
        .venue_order_id(venue_order_id.map(VenueOrderId::from))
        .end(end.map(|value| parse_execution_time(value).unwrap()))
        .build()
        .unwrap();
    let mut collector = FillReportCollector::new(&context, &cmd, UnixNanos::default());

    collector.push(Ok(Executions::ExecutionData(
        create_test_mes_execution_data(0),
    )));
    let (evidence, _) = collector.finish();

    assert_eq!(evidence.missing_commissions.len(), usize::from(recorded));
    assert_eq!(!evidence.missing_instruments.is_empty(), recorded);
    assert!(evidence.reports.is_empty());
    assert_eq!(evidence.into_fill_reports().is_err(), recorded);
}

// Applies a mass status the way startup reconciliation does, through the execution manager and a
// real execution engine holding the client, and returns the unresolved position diagnostics
fn reconcile_startup_snapshot(
    client: InteractiveBrokersExecutionClient,
    cache: &Rc<RefCell<Cache>>,
    mass_status: &ExecutionMassStatus,
) -> Vec<String> {
    let account_state = AccountState::new(
        client.core.account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::from("1000000 USD"),
            Money::from("0 USD"),
            Money::from("1000000 USD"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::USD()),
    );
    cache
        .borrow_mut()
        .add_account(AccountAny::Margin(MarginAccount::new(account_state, true)))
        .unwrap();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut manager = ExecutionManager::new(
        clock.clone(),
        cache.clone(),
        ExecutionManagerConfig::default(),
    )
    .unwrap();
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let exec_engine = RefCell::new(engine);

    manager
        .reconcile_execution_mass_status(mass_status, &exec_engine)
        .unresolved_positions
}

#[rstest]
#[case::all_orders_reported(false, true)]
#[case::completed_order_skipped(true, false)]
fn test_startup_report_window_reflects_skipped_completed_orders(
    #[case] skipped_completed_orders_in_window: bool,
    #[case] complete: bool,
) {
    let (client, _, _) = create_test_execution_client();
    let start = Some(UnixNanos::new(1));

    let orders = OrderEvidence {
        reports: Vec::new(),
        open_order_ids: AHashSet::new(),
        skipped_completed_orders_in_window,
    };

    let mass_status = client
        .assemble_mass_status(
            UnixNanos::new(2),
            start,
            orders,
            FillEvidence::default(),
            Vec::new(),
        )
        .unwrap();

    assert_eq!(mass_status.lookback_start(), start);
    assert_eq!(mass_status.reports_complete(), complete);
}

// The commission gap defers a terminal order. A working order would leave untracked exposure
// if its report were dropped, so the snapshot must fail.
#[rstest]
#[case::terminal(Some(OrderStatus::Filled), false, None)]
#[case::working(
    Some(OrderStatus::PartiallyFilled),
    true,
    Some("Cannot reconcile working IB order PERM-1560507249 with a missing commission report")
)]
#[case::pending_at_venue(
    Some(OrderStatus::Submitted),
    true,
    Some("Cannot reconcile working IB order PERM-1560507249 with a missing commission report")
)]
#[case::inactive_in_open_snapshot(
    Some(OrderStatus::Rejected),
    true,
    Some("Cannot reconcile working IB order PERM-1560507249 with a missing commission report")
)]
#[case::missing_order_status(
    None,
    false,
    Some("Cannot confirm IB order PERM-1560507249 with a missing commission report is terminal")
)]
fn test_startup_reconciles_order_with_missing_commission(
    #[case] affected_status: Option<OrderStatus>,
    #[case] affected_seen_open: bool,
    #[case] expected_error: Option<&str>,
) {
    let (client, _, cache) = create_test_execution_client();
    let mes = InstrumentAny::from(create_test_mes_instrument());
    let aapl = InstrumentAny::from(equity_aapl());
    client
        .instrument_provider
        .insert_test_instrument(mes.clone(), MES_CONTRACT_ID, 1);
    client
        .instrument_provider
        .insert_test_instrument(aapl.clone(), 265_598, 1);
    cache.borrow_mut().add_instrument(mes.clone()).unwrap();
    cache.borrow_mut().add_instrument(aapl.clone()).unwrap();

    let context = report_context(&client);
    let cmd = create_test_fills_cmd();
    let mut collector = FillReportCollector::new(&context, &cmd, UnixNanos::default());
    let mut uncommissioned = create_test_mes_execution_data(1);
    uncommissioned.execution.order_id = MES_SESSION_EXECUTIONS[0].5;
    uncommissioned.execution.perm_id = MES_SESSION_EXECUTIONS[0].6;
    uncommissioned.execution.shares = 1.0;
    uncommissioned.execution.price = 7881.75;

    for item in [
        Executions::ExecutionData(create_test_mes_execution_data(0)),
        Executions::CommissionReport(create_test_commission_report(
            MES_SESSION_EXECUTIONS[0].0,
            0.61,
        )),
        Executions::ExecutionData(uncommissioned),
        Executions::ExecutionData(create_test_mes_execution_data(4)),
        Executions::CommissionReport(create_test_commission_report(
            MES_SESSION_EXECUTIONS[4].0,
            1.22,
        )),
        Executions::ExecutionData(create_test_stock_execution_data(
            265_598,
            123,
            "exec-aapl-001",
        )),
        Executions::CommissionReport(create_test_commission_report("exec-aapl-001", 1.25)),
    ] {
        collector.push(Ok(item));
    }
    let (evidence, _) = collector.finish();

    let filled_order_report = |instrument_id: InstrumentId, venue_order_id: &str, quantity| {
        OrderStatusReport::new(
            client.core.account_id,
            instrument_id,
            None,
            VenueOrderId::from(venue_order_id),
            OrderSide::Buy.into(),
            OrderType::Market,
            TimeInForce::Day,
            OrderStatus::Filled,
            Quantity::from(quantity),
            Quantity::from(quantity),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
    };
    let working_stop = OrderStatusReport::new(
        client.core.account_id,
        mes.id(),
        None,
        VenueOrderId::from("PERM-1560507300"),
        OrderSide::Sell.into(),
        OrderType::StopMarket,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        Quantity::from(4),
        Quantity::from(0),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    )
    .with_trigger_price(Price::from("7800.00"))
    .with_trigger_type(TriggerType::Default);
    let mut order_reports = vec![
        filled_order_report(mes.id(), "PERM-1560507258", 2),
        working_stop,
        filled_order_report(aapl.id(), "123", 10),
    ];

    if let Some(status) = affected_status {
        let mut affected_order = filled_order_report(mes.id(), "PERM-1560507249", 2);
        affected_order.order_status = status;
        if !status.is_closed() {
            affected_order.quantity = Quantity::from(3);
            affected_order.order_type = OrderType::Limit;
            affected_order.price = Some(Price::from("7882.00"));
        }

        order_reports.push(affected_order);
    }

    let position_reports = vec![
        create_test_mes_position_report(&client, PositionSide::Long, 4, 39_409.375),
        PositionStatusReport::new(
            client.core.account_id,
            aapl.id(),
            PositionSide::Long,
            Quantity::from(10),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
            None,
            Some(Decimal::from_str("150.25").unwrap()),
        ),
    ];

    let mut open_order_ids = AHashSet::from([VenueOrderId::from("PERM-1560507300")]);
    if affected_seen_open {
        open_order_ids.insert(VenueOrderId::from("PERM-1560507249"));
    }

    let order_evidence = OrderEvidence {
        reports: order_reports,
        open_order_ids,
        skipped_completed_orders_in_window: false,
    };

    let mass_status = client.assemble_mass_status(
        UnixNanos::new(2),
        Some(UnixNanos::new(1)),
        order_evidence,
        evidence,
        position_reports,
    );

    if let Some(expected_error) = expected_error {
        assert_eq!(mass_status.unwrap_err().to_string(), expected_error);
        return;
    }

    let mass_status = mass_status.unwrap();

    assert!(!mass_status.reports_complete());

    let unresolved = reconcile_startup_snapshot(client, &cache, &mass_status);

    let cache = cache.borrow();
    let order = |venue_order_id: &str| {
        cache
            .client_order_id(&VenueOrderId::from(venue_order_id))
            .and_then(|client_order_id| cache.order(client_order_id))
    };
    assert_eq!(
        order("123")
            .expect("the other instrument reconciles")
            .filled_qty(),
        Quantity::from(10)
    );
    assert!(
        order("PERM-1560507249").is_none(),
        "the order missing a commission report is left out"
    );
    assert_eq!(
        order("PERM-1560507258")
            .expect("the complete order reconciles")
            .filled_qty(),
        Quantity::from(2)
    );
    let stop = order("PERM-1560507300").expect("the working stop is tracked");
    assert!(stop.is_open());
    assert_eq!(stop.filled_qty(), Quantity::from(0));

    // Reconciliation restores the reported four at IB's average cost (7881.875, at the price
    // precision), so the missing execution's price is not taken from the affected order's
    // commissioned fill (7880.75)
    let positions = cache.positions_open(None, Some(&mes.id()), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].signed_qty, Decimal::from(4));
    assert_eq!(
        positions[0].avg_px_open,
        Decimal::from_str("7881.88").unwrap()
    );
    assert!(unresolved.is_empty(), "{unresolved:?}");
}

// The account in #5350 was flat after a round trip whose opening execution had no commission
// report: startup must proceed, with the opening order left out and the position flat
#[rstest]
fn test_startup_proceeds_on_flat_account_with_execution_missing_commission() {
    let (client, _, cache) = create_test_execution_client();
    let mes = InstrumentAny::from(create_test_mes_instrument());
    client
        .instrument_provider
        .insert_test_instrument(mes.clone(), MES_CONTRACT_ID, 1);
    cache.borrow_mut().add_instrument(mes.clone()).unwrap();

    let context = report_context(&client);
    let cmd = create_test_fills_cmd();
    let mut collector = FillReportCollector::new(&context, &cmd, UnixNanos::default());
    for item in [
        Executions::ExecutionData(create_test_mes_execution_data(0)),
        Executions::ExecutionData(create_test_mes_execution_data(2)),
        Executions::CommissionReport(create_test_commission_report(
            MES_SESSION_EXECUTIONS[2].0,
            0.61,
        )),
    ] {
        collector.push(Ok(item));
    }
    let (evidence, _) = collector.finish();
    let filled_order_report = |venue_order_id: &str, side: OrderSide| {
        OrderStatusReport::new(
            client.core.account_id,
            mes.id(),
            None,
            VenueOrderId::from(venue_order_id),
            side.into(),
            OrderType::Market,
            TimeInForce::Day,
            OrderStatus::Filled,
            Quantity::from(1),
            Quantity::from(1),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
    };
    let order_reports = vec![
        filled_order_report("PERM-1560507249", OrderSide::Buy),
        filled_order_report("PERM-1560507251", OrderSide::Sell),
    ];

    let order_evidence = OrderEvidence {
        reports: order_reports,
        open_order_ids: AHashSet::new(),
        skipped_completed_orders_in_window: false,
    };

    let mass_status = client
        .assemble_mass_status(
            UnixNanos::new(2),
            None,
            order_evidence,
            evidence,
            Vec::new(),
        )
        .unwrap();
    let positions = mass_status.position_reports();

    let [flat] = positions[&mes.id()].as_slice() else {
        panic!("expected one flat MES position report");
    };

    assert_eq!(flat.position_side, PositionSide::Flat);
    assert_eq!(flat.signed_decimal_qty, Decimal::ZERO);

    let unresolved = reconcile_startup_snapshot(client, &cache, &mass_status);

    assert!(unresolved.is_empty(), "{unresolved:?}");
    let cache = cache.borrow();
    assert!(
        cache
            .client_order_id(&VenueOrderId::from("PERM-1560507249"))
            .is_none()
    );
    assert!(
        cache
            .client_order_id(&VenueOrderId::from("PERM-1560507251"))
            .is_some()
    );
    assert!(
        cache
            .positions_open(None, Some(&mes.id()), None, None, None)
            .is_empty()
    );
}

#[rstest]
#[case::unchanged(4, 39_409.375, false)]
#[case::quantity_changed(5, 39_409.375, true)]
#[case::average_cost_changed(4, 39_410.50, true)]
fn test_startup_checks_position_stability(
    #[case] after_qty: u64,
    #[case] after_cost: f64,
    #[case] changed: bool,
) {
    let (client, _, _) = create_test_execution_client();
    let before = create_test_mes_position_report(&client, PositionSide::Long, 4, 39_409.375);
    let after = create_test_mes_position_report(&client, PositionSide::Long, after_qty, after_cost);

    let result = InteractiveBrokersExecutionClient::confirm_positions_stable(&[before], &[after]);

    assert_eq!(result.is_err(), changed);
}

#[rstest]
fn test_startup_covers_each_leg_of_a_deferred_combo() {
    let (client, _, _) = create_test_execution_client();
    let account_id = client.core.account_id;
    let venue_order_id = VenueOrderId::from("PERM-99001");
    let missing_fee_leg = create_test_leg_instrument();
    let flat_leg = InstrumentId::from("SPY C410.SMART");
    let spread = create_test_spread_instrument();
    let ts = UnixNanos::new(1);

    let order = OrderStatusReport::new(
        account_id,
        spread,
        None,
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Market,
        TimeInForce::Day,
        OrderStatus::Filled,
        Quantity::from(3),
        Quantity::from(3),
        ts,
        ts,
        ts,
        None,
    );

    let position = PositionStatusReport::new(
        account_id,
        missing_fee_leg,
        PositionSide::Long,
        Quantity::from(3),
        ts,
        ts,
        None,
        None,
        Some(dec!(19.25)),
    );

    let evidence = FillEvidence {
        missing_commissions: vec![MissingCommission {
            execution_id: String::from("exec-spread-leg-missing-fee"),
            venue_order_id,
        }],
        ..Default::default()
    };

    let order_evidence = OrderEvidence {
        reports: vec![order],
        open_order_ids: AHashSet::new(),
        skipped_completed_orders_in_window: false,
    };

    let mass_status = client
        .assemble_mass_status(ts, None, order_evidence, evidence, vec![position.clone()])
        .unwrap();
    let reports = mass_status.position_reports();

    assert!(mass_status.order_reports().is_empty());
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[&missing_fee_leg], vec![position]);

    let [flat] = reports[&flat_leg].as_slice() else {
        panic!("expected one flat position report");
    };

    assert_eq!(flat.position_side, PositionSide::Flat);
    assert_eq!(flat.signed_decimal_qty, Decimal::ZERO);
}

#[rstest]
#[case::complete(false)]
#[case::missing_leg_commission(true)]
fn test_fill_report_collector_partitions_combo_executions(#[case] missing_leg_commission: bool) {
    let (client, _, _) = create_test_execution_client();
    let mut leg = equity_aapl();
    leg.id = create_test_leg_instrument();
    client
        .instrument_provider
        .insert_test_instrument(InstrumentAny::from(leg), 12345, 1);
    let context = report_context(&client);
    let cmd = create_test_fills_cmd();
    let mut collector = FillReportCollector::new(&context, &cmd, UnixNanos::default());
    let mut combo = create_test_bag_execution_data(7001, "exec-combo-001");
    combo.execution.perm_id = 99_001;
    let mut leg_exec = create_test_execution_data(7001, "exec-leg-001", 1.0, 3.25, "BOT");
    leg_exec.execution.perm_id = 99_001;

    collector.push(Ok(Executions::ExecutionData(combo)));
    collector.push(Ok(Executions::ExecutionData(leg_exec)));
    if !missing_leg_commission {
        collector.push(Ok(Executions::CommissionReport(
            create_test_commission_report("exec-leg-001", 0.65),
        )));
    }

    let (evidence, combo_executions) = collector.finish();

    assert!(evidence.reports.is_empty());

    if missing_leg_commission {
        assert_eq!(
            evidence.orders_missing_commission(),
            AHashSet::from([VenueOrderId::from("PERM-99001")]),
        );
        assert!(evidence.combo_leg_reports.is_empty());
        assert!(combo_executions.is_empty());
        return;
    }

    assert_eq!(evidence.combo_leg_reports.len(), 1);
    let leg_report = &evidence.combo_leg_reports[0];
    assert_eq!(leg_report.instrument_id, create_test_leg_instrument());
    assert_eq!(leg_report.trade_id, TradeId::from("exec-leg-001"));
    assert_eq!(leg_report.venue_order_id, VenueOrderId::from("PERM-99001"));
    assert_eq!(leg_report.order_side, OrderSide::Buy);
    assert_eq!(leg_report.last_qty, Quantity::from(1));
    assert_eq!(leg_report.last_px, Price::from("3.25"));
    assert_eq!(leg_report.commission, Money::from("0.65 USD"));
    assert!(!evidence.missing_all);
    assert!(evidence.missing_instruments.is_empty());
    assert_eq!(combo_executions.len(), 1);
    assert_eq!(combo_executions[0].execution.execution_id, "exec-combo-001");
}

// ZCZ6 as a data client caches it: IB contract and price magnifier 100 in `info`
fn create_magnified_zc_future() -> InstrumentAny {
    let contract = Contract {
        contract_id: 815_824_252,
        symbol: IBSymbol::from("ZC"),
        security_type: SecurityType::Future,
        exchange: Exchange::from("CBOT"),
        currency: IBCurrency::from("USD"),
        ..Default::default()
    };

    let info = Params::new(
        [
            (
                "contract".to_string(),
                crate::common::contract_to_json_value(&contract),
            ),
            ("priceMagnifier".to_string(), serde_json::Value::from(100)),
        ]
        .into(),
    );
    let instrument = FuturesContract::builder()
        .instrument_id(InstrumentId::from("ZCZ6.CBOT"))
        .raw_symbol(Symbol::from("ZCZ6"))
        .asset_class(AssetClass::Commodity)
        .exchange(Ustr::from("CBOT"))
        .underlying(Ustr::from("ZC"))
        .activation_ns(UnixNanos::default())
        .expiration_ns(UnixNanos::from(1_797_638_400_000_000_000))
        .currency(Currency::USD())
        .price_precision(4)
        .price_increment(Price::from("0.0025"))
        .multiplier(Quantity::from(5000))
        .lot_size(Quantity::from(1))
        .info(info)
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    InstrumentAny::FuturesContract(instrument)
}

#[rstest]
#[case::explicit(Some(*IB_CLIENT_ID), false, true)]
#[case::default(None, true, true)]
#[case::explicit_other(Some(ClientId::from("OTHER")), true, false)]
fn test_instrument_subscription_follows_broker_routes(
    #[case] route: Option<ClientId>,
    #[case] default_broker: bool,
    #[case] receives: bool,
) {
    let (mut client, _, cache) = create_test_execution_client();
    let instrument = create_magnified_zc_future();
    let id = instrument.id();
    if let Some(route) = route {
        cache.borrow_mut().add_client_route(route, id.venue);
    }

    if default_broker {
        cache.borrow_mut().set_default_client(client.client_id());
    }

    client.start().unwrap();
    publish_instrument(get_instrument_topic(id), &instrument);

    let provider = &client.instrument_provider;
    assert_eq!(provider.find(&id).as_ref(), receives.then_some(&instrument));
    assert_eq!(
        provider.get_price_magnifier(&id),
        if receives { 100 } else { 1 }
    );
}

#[rstest]
fn instrument_cached_after_client_creation_prices_orders_with_its_magnifier() {
    let (client, _exec_receiver, cache) = create_test_execution_client();
    let instrument = create_magnified_zc_future();
    let instrument_id = instrument.id();
    cache.borrow_mut().add_instrument(instrument).unwrap();
    assert_eq!(
        client.instrument_provider.price_magnifier(&instrument_id),
        None
    );

    client.seed_price_magnifiers_from_cache([instrument_id]);

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("4.8625"))
        .quantity(Quantity::from(1))
        .build();
    let ib_order =
        nautilus_order_to_ib_order(&order, &client.instrument_provider, 1, "O-1").unwrap();
    assert_eq!(ib_order.limit_price, Some(486.25));
    assert_eq!(
        client
            .instrument_provider
            .resolve_contract_for_instrument(instrument_id)
            .unwrap()
            .contract_id,
        815_824_252
    );
}

#[derive(Clone, Copy, Debug)]
enum CancelWhileAwaiting {
    None,
    Order,
    AllOrders,
}

// Adds an INITIALIZED ZCZ6 limit order to the cache, as a strategy submits it
fn add_initialized_zc_order(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: &str,
    side: OrderSide,
) -> OrderAny {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(InstrumentId::from("ZCZ6.CBOT"))
        .client_order_id(ClientOrderId::from(client_order_id))
        .side(side)
        .price(Price::from("4.8625"))
        .quantity(Quantity::from(1))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*IB_CLIENT_ID), false)
        .unwrap();
    order
}

// Requests the cancel the case names, through the client's command entry points
fn request_cancel_while_awaiting(
    client: &InteractiveBrokersExecutionClient,
    cancel: CancelWhileAwaiting,
    order: &OrderAny,
) {
    match cancel {
        CancelWhileAwaiting::None => {}
        CancelWhileAwaiting::Order => {
            let cmd = CancelOrder::new(
                client.core.trader_id,
                Some(client.core.client_id),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            );
            client.cancel_order(cmd).unwrap();
        }
        CancelWhileAwaiting::AllOrders => {
            let cmd = CancelAllOrders::new(
                client.core.trader_id,
                Some(client.core.client_id),
                order.strategy_id(),
                order.instrument_id(),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            );
            client.cancel_all_orders(cmd).unwrap();
        }
    }
}

#[rstest]
#[case::not_canceled(CancelWhileAwaiting::None)]
#[case::cancel_order(CancelWhileAwaiting::Order)]
#[case::cancel_all_orders(CancelWhileAwaiting::AllOrders)]
#[tokio::test]
async fn cancel_while_price_magnifier_loads_stops_the_submission(
    #[case] cancel: CancelWhileAwaiting,
) {
    let (client, mut rx, cache) = create_test_execution_client();
    *client.next_order_id.lock() = 100;
    let instrument = create_magnified_zc_future();
    let order = add_initialized_zc_order(&cache, "O-AWAITING-001", OrderSide::Buy);
    let cmd = SubmitOrder::from_order(
        &order,
        client.core.trader_id,
        Some(client.core.client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    InteractiveBrokersExecutionClient::register_awaiting_submission(
        order.client_order_id(),
        awaiting_submission(&order),
        &client.orders,
    )
    .unwrap();

    // The contract details response is held until the cancel has been requested
    let (requested_tx, requested_rx) = tokio::sync::oneshot::channel::<()>();
    let (response_tx, response_rx) = tokio::sync::oneshot::channel::<()>();
    let provider = Arc::clone(&client.instrument_provider);
    let price_magnifier = async {
        requested_tx.send(()).unwrap();
        response_rx.await?;
        provider.add_cached_instruments([instrument.clone()]);
        provider
            .price_magnifier(&instrument.id())
            .context("no price magnifier")
    };
    let exec_sender = get_exec_event_sender();
    let order_submit_lock = Arc::clone(&client.order_submit_lock);
    let prepare = InteractiveBrokersExecutionClient::prepare_submit_order(
        &cmd,
        price_magnifier,
        &client.orders,
        &client.next_order_id,
        &client.instrument_provider,
        &exec_sender,
        get_atomic_clock_realtime(),
        client.ib_account,
        &order_submit_lock,
    );
    let respond = async {
        requested_rx.await.unwrap();
        request_cancel_while_awaiting(&client, cancel, &order);
        response_tx.send(()).unwrap();
    };

    let (prepared, ()) = tokio::join!(prepare, respond);
    let prepared = prepared.unwrap();

    let state = client.orders.lock().unwrap();
    assert!(state.awaiting_submission.is_empty());

    if matches!(cancel, CancelWhileAwaiting::None) {
        let prepared = prepared.expect("an uncanceled order is prepared for IB");
        assert_eq!(prepared.ib_order.limit_price, Some(486.25));
        assert_eq!(
            state.order_id_map.get(&order.client_order_id()),
            Some(&prepared.ib_order_id)
        );
        assert!(rx.try_recv().is_err());
        return;
    }

    assert!(prepared.is_none(), "a canceled order must not reach IB");
    assert!(state.order_id_map.is_empty());
    assert!(state.active_orders.is_empty());

    match next_order_event(&mut rx) {
        OrderEventAny::Canceled(event) => {
            assert_eq!(event.client_order_id, order.client_order_id());
            assert_eq!(event.strategy_id, order.strategy_id());
            assert_eq!(event.instrument_id, order.instrument_id());
            assert_eq!(event.venue_order_id, None);
            assert_eq!(event.account_id, Some(client.core.account_id));
        }
        event => panic!("Expected OrderCanceled, was {event:?}"),
    }
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[case::not_canceled(CancelWhileAwaiting::None)]
#[case::cancel_order(CancelWhileAwaiting::Order)]
#[case::cancel_all_orders(CancelWhileAwaiting::AllOrders)]
#[tokio::test]
async fn cancel_while_price_magnifier_loads_stops_the_order_list(
    #[case] cancel: CancelWhileAwaiting,
) {
    let (client, mut rx, cache) = create_test_execution_client();
    *client.next_order_id.lock() = 100;
    let instrument = create_magnified_zc_future();
    let entry = add_initialized_zc_order(&cache, "O-AWAITING-001", OrderSide::Buy);
    let exit = add_initialized_zc_order(&cache, "O-AWAITING-002", OrderSide::Sell);
    let orders = vec![entry.clone(), exit.clone()];
    let order_list = OrderList::new(
        OrderListId::from("OL-AWAITING-001"),
        entry.instrument_id(),
        entry.strategy_id(),
        vec![entry.client_order_id(), exit.client_order_id()],
        UnixNanos::default(),
    );
    let cmd = SubmitOrderList::new(
        client.core.trader_id,
        Some(client.core.client_id),
        entry.strategy_id(),
        order_list,
        vec![
            OrderInitialized::from(&entry),
            OrderInitialized::from(&exit),
        ],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    for order in &orders {
        InteractiveBrokersExecutionClient::register_awaiting_submission(
            order.client_order_id(),
            awaiting_submission(order),
            &client.orders,
        )
        .unwrap();
    }

    let (requested_tx, requested_rx) = tokio::sync::oneshot::channel::<()>();
    let (response_tx, response_rx) = tokio::sync::oneshot::channel::<()>();
    let provider = Arc::clone(&client.instrument_provider);
    let price_magnifiers = async {
        requested_tx.send(()).unwrap();
        response_rx.await?;
        provider.add_cached_instruments([instrument.clone()]);
        Ok(())
    };
    let exec_sender = get_exec_event_sender();
    let order_submit_lock = Arc::clone(&client.order_submit_lock);
    let prepare = InteractiveBrokersExecutionClient::prepare_submit_order_list(
        &cmd,
        &orders,
        price_magnifiers,
        &client.orders,
        &client.next_order_id,
        &client.instrument_provider,
        &exec_sender,
        get_atomic_clock_realtime(),
        client.ib_account,
        entry.strategy_id(),
        &order_submit_lock,
    );
    let respond = async {
        requested_rx.await.unwrap();
        request_cancel_while_awaiting(&client, cancel, &entry);
        response_tx.send(()).unwrap();
    };

    let (prepared, ()) = tokio::join!(prepare, respond);
    let prepared = prepared.unwrap();

    let state = client.orders.lock().unwrap();
    assert!(state.awaiting_submission.is_empty());

    match cancel {
        CancelWhileAwaiting::None => {
            let prepared = prepared.expect("an uncanceled list is prepared for IB");
            assert_eq!(prepared.orders.len(), 2);
            for order in &orders {
                assert_eq!(
                    state.order_id_map.get(&order.client_order_id()),
                    prepared.ib_order_ids.get(&order.client_order_id())
                );
            }
            assert!(rx.try_recv().is_err());
            return;
        }
        CancelWhileAwaiting::Order => {
            // One canceled order stops the whole list, and its sibling is denied
            match next_order_event(&mut rx) {
                OrderEventAny::Canceled(event) => {
                    assert_eq!(event.client_order_id, entry.client_order_id());
                }
                event => panic!("Expected OrderCanceled, was {event:?}"),
            }

            match next_order_event(&mut rx) {
                OrderEventAny::Denied(event) => {
                    assert_eq!(event.client_order_id, exit.client_order_id());
                    assert_eq!(
                        event.reason.as_str(),
                        "ORDER_LIST_INVALID: order list not submitted: O-AWAITING-001 canceled before submission"
                    );
                }
                event => panic!("Expected OrderDenied, was {event:?}"),
            }
        }
        CancelWhileAwaiting::AllOrders => {
            for expected in [entry.client_order_id(), exit.client_order_id()] {
                match next_order_event(&mut rx) {
                    OrderEventAny::Canceled(event) => assert_eq!(event.client_order_id, expected),
                    event => panic!("Expected OrderCanceled, was {event:?}"),
                }
            }
        }
    }

    assert!(prepared.is_none(), "a canceled list must not reach IB");
    assert!(state.order_id_map.is_empty());
    assert!(state.active_orders.is_empty());
    assert!(rx.try_recv().is_err());
}

#[rstest]
fn seed_instruments_from_cache_adds_instruments_loaded_by_data_client() {
    let (client, _rx, cache) = create_test_execution_client();
    let instrument_id = InstrumentId::from("AAPL.NASDAQ");
    let absent_id = InstrumentId::from("MSFT.NASDAQ");

    let contract = Contract {
        contract_id: 265_598,
        symbol: IBSymbol::from("AAPL"),
        security_type: SecurityType::Stock,
        exchange: Exchange::from("SMART"),
        currency: IBCurrency::from("USD"),
        ..Default::default()
    };

    let info = Params::new(
        [
            (
                String::from("contract"),
                crate::common::contracts::contract_to_json_value(&contract),
            ),
            (String::from("priceMagnifier"), serde_json::Value::from(1)),
        ]
        .into(),
    );
    let instrument: InstrumentAny = CurrencyPair::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::from("AAPL"))
        .base_currency(Currency::from("EUR"))
        .quote_currency(Currency::from("USD"))
        .price_precision(2)
        .size_precision(0)
        .price_increment(Price::from("0.01"))
        .size_increment(Quantity::from(1))
        .maybe_info(Some(info))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap()
        .into();
    cache.borrow_mut().add_instrument(instrument).unwrap();
    assert!(client.instrument_provider.find(&instrument_id).is_none());

    client.seed_instruments_from_cache([instrument_id, absent_id]);

    assert!(client.instrument_provider.find(&instrument_id).is_some());
    assert_eq!(
        client
            .instrument_provider
            .resolve_contract_for_instrument(instrument_id)
            .unwrap(),
        contract
    );
    assert!(client.instrument_provider.find(&absent_id).is_none());
}

#[rstest]
#[case::option_alias(false, false, true)]
#[case::spread_alias(true, false, true)]
#[case::option_reporting_owner(false, true, true)]
#[case::spread_reporting_owner(true, true, true)]
#[case::option_loaded_from_cache(false, true, false)]
fn seed_instruments_from_cache_keeps_runtime_occ_listing_provenance(
    #[case] spread: bool,
    #[case] mark_owner: bool,
    #[case] alias_is_held: bool,
) {
    let (client, _, cache) = create_test_execution_client();
    let provider = &client.instrument_provider;
    let xcbo = InstrumentId::from("AAPL  270115C00150000.XCBO");
    let opra = InstrumentId::new(xcbo.symbol, Venue::from("OPRA"));
    let (alias_id, owner_id) = if mark_owner {
        (opra, xcbo)
    } else {
        (xcbo, opra)
    };

    let contract_id = 12345;

    let contract = Contract {
        contract_id,
        ..Default::default()
    };

    let mut option = nautilus_model::instruments::stubs::option_contract_appl();
    option.id = alias_id;
    option.underlying_instrument_id = Some(InstrumentId::from("AAPL.XNAS"));
    if alias_is_held {
        provider.insert_test_instrument(option.clone().into(), contract_id, 7);
    } else {
        option.info = Some(Params::new(
            [
                (
                    String::from("contract"),
                    crate::common::contracts::contract_to_json_value(&contract),
                ),
                (String::from("priceMagnifier"), serde_json::Value::from(1)),
            ]
            .into(),
        ));
        cache
            .borrow_mut()
            .add_instrument(option.clone().into())
            .unwrap();
    }

    option.id = owner_id;
    option.info = None;
    provider.insert_test_instrument(option.clone().into(), contract_id, 7);

    option.id = xcbo;

    let published_contract = Contract {
        exchange: Exchange::from("SMART"),
        ..contract.clone()
    };

    option.underlying_instrument_id = None;
    option.info = Some(Params::new(
        [
            (
                crate::providers::instruments::OCC_LISTING_BY_ID.to_string(),
                serde_json::Value::Bool(true),
            ),
            (
                String::from("contract"),
                crate::common::contracts::contract_to_json_value(&published_contract),
            ),
            (String::from("priceMagnifier"), serde_json::Value::from(9)),
        ]
        .into(),
    ));
    cache.borrow_mut().add_instrument(option.into()).unwrap();

    let instrument_id = if spread {
        let other_leg = InstrumentId::new(Symbol::from("AAPL  270115C00155000"), alias_id.venue);
        let spread_id =
            crate::common::spreads::create_spread_instrument_id(&[(alias_id, 1), (other_leg, -1)])
                .unwrap();
        provider.insert_test_contract(
            spread_id,
            create_test_bag_execution_data(100, "exec").contract,
        );
        spread_id
    } else {
        alias_id
    };

    assert!(
        provider
            .conflicting_occ_execution_owner(instrument_id)
            .is_none()
    );

    client.seed_instruments_from_cache([instrument_id]);

    let InstrumentAny::OptionContract(cached) = provider.find(&xcbo).unwrap() else {
        panic!("expected cached option contract");
    };

    let error =
        InteractiveBrokersExecutionClient::resolve_contract_for_instrument(instrument_id, provider)
            .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Cannot submit {instrument_id}: IB contract ID {contract_id} is reported under {owner_id}"
        ),
    );
    assert!(!client.provides_bulk_position_coverage(alias_id));
    assert_eq!(
        cached.underlying_instrument_id,
        Some(InstrumentId::from("AAPL.XNAS"))
    );
    assert_eq!(provider.instrument_id_to_ib_contract(&xcbo), Some(contract));
    assert_eq!(provider.price_magnifier(&xcbo), Some(7));
    assert_eq!(
        provider.get_instrument_id_by_contract_id(contract_id),
        Some(owner_id)
    );
}

/// Order-update stream stand-in that counts live instances, so a test can check that the
/// previous stream was dropped before the next bind.
struct LiveCountedSubscription {
    inner: ChannelSubscription<OrderUpdate>,
    live: Arc<std::sync::atomic::AtomicUsize>,
}

impl LiveCountedSubscription {
    fn new(
        inner: ChannelSubscription<OrderUpdate>,
        live: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        live.fetch_add(1, Ordering::SeqCst);
        Self {
            inner,
            live: Arc::clone(live),
        }
    }
}

impl Drop for LiveCountedSubscription {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl futures_util::Stream for LiveCountedSubscription {
    type Item = Result<ibapi::subscriptions::SubscriptionItem<OrderUpdate>, ibapi::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.inner).poll_next(cx)
    }
}

type OrderUpdateChannel = (
    tokio::sync::mpsc::UnboundedSender<Result<OrderUpdate, ibapi::Error>>,
    ChannelSubscription<OrderUpdate>,
);

fn order_update_channel() -> OrderUpdateChannel {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    (sender, ChannelSubscription::new(receiver))
}

/// A bind factory handing out the queued streams in order; `None` is a failed bind. Sends
/// on the returned channel per call, counts the calls, and counts binds made while a
/// previous stream was still alive.
fn bind_queue(
    streams: Vec<Option<ChannelSubscription<OrderUpdate>>>,
    live: &Arc<std::sync::atomic::AtomicUsize>,
) -> (
    impl FnMut() -> std::future::Ready<anyhow::Result<LiveCountedSubscription>>,
    tokio::sync::mpsc::UnboundedReceiver<()>,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let (bound_tx, bound_rx) = tokio::sync::mpsc::unbounded_channel();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let binds_while_live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let violations = Arc::clone(&binds_while_live);
    let live = Arc::clone(live);
    let mut queue: std::collections::VecDeque<_> = streams.into();
    let bind = move || {
        counter.fetch_add(1, Ordering::SeqCst);
        if live.load(Ordering::SeqCst) != 0 {
            violations.fetch_add(1, Ordering::SeqCst);
        }
        let _ = bound_tx.send(());
        std::future::ready(match queue.pop_front() {
            Some(Some(stream)) => Ok(LiveCountedSubscription::new(stream, &live)),
            _ => Err(anyhow::anyhow!("no order update stream")),
        })
    };
    (bind, bound_rx, calls, binds_while_live)
}

async fn run_order_update_stream_for_test<B, F>(
    orders: &OrderTracker,
    exec_sender: tokio::sync::mpsc::UnboundedSender<ExecutionEvent>,
    initial: LiveCountedSubscription,
    bind: B,
    is_client_alive: impl Fn() -> bool,
    cancel: CancellationToken,
) -> OrderUpdateLoopOutcome
where
    B: FnMut() -> F,
    F: std::future::Future<Output = anyhow::Result<LiveCountedSubscription>>,
{
    let instrument_provider = create_test_instrument_provider();
    let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
    let pending_execution_cache = Arc::new(Mutex::new(PendingExecutionCache::new()));
    let position_tracker = create_position_tracker();

    InteractiveBrokersExecutionClient::run_order_update_stream(
        initial,
        bind,
        is_client_alive,
        cancel,
        RebindDelays {
            after_stream: Duration::from_millis(10),
            after_bind_failure: Duration::from_millis(10),
        },
        orders,
        &instrument_provider,
        &exec_sender.into(),
        nautilus_core::time::get_atomic_clock_realtime(),
        AccountId::from("IB-001"),
        Ustr::from("001"),
        &commission_cache,
        &pending_execution_cache,
        &position_tracker,
        None,
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn test_run_order_update_stream_rebinds_after_error_and_end() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let instrument_id = create_test_spread_instrument();

    for order_id in [7101, 7102] {
        let client_order_id = ClientOrderId::from(format!("O-REBIND-{order_id}").as_str());
        insert_tracked_order(
            &orders,
            order_id,
            create_tracked_order_context(client_order_id, instrument_id),
        );
    }
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // Stream A: two items, then a terminal error.
    let (sender_a, stream_a) = order_update_channel();
    sender_a
        .send(Ok(OrderUpdate::OpenOrder(create_test_open_order(
            7101,
            "Submitted",
            "",
        ))))
        .unwrap();
    sender_a
        .send(Ok(OrderUpdate::OrderStatus(create_test_order_status(
            7101,
            "Cancelled",
        ))))
        .unwrap();
    sender_a
        .send(Err(ibapi::Error::Parse(
            0,
            String::new(),
            "empty Action".to_string(),
        )))
        .unwrap();
    // Stream B: an open order and its status, then it ends (sender dropped).
    let (sender_b, stream_b) = order_update_channel();
    sender_b
        .send(Ok(OrderUpdate::OpenOrder(create_test_open_order(
            7102,
            "Submitted",
            "",
        ))))
        .unwrap();
    sender_b
        .send(Ok(OrderUpdate::OrderStatus(create_test_order_status(
            7102,
            "Submitted",
        ))))
        .unwrap();
    drop(sender_b);
    // Stream C: stays open until the loop is stopped.
    let (_sender_c, stream_c) = order_update_channel();

    // Bind 1 fails (retry path), bind 2 hands out B, bind 3 hands out C.
    let (bind, mut binds, calls, binds_while_live) =
        bind_queue(vec![None, Some(stream_b), Some(stream_c)], &live);
    let initial = LiveCountedSubscription::new(stream_a, &live);
    let cancel = CancellationToken::new();

    let controller = async {
        for expected in ["Accepted", "Canceled", "Accepted"] {
            let event = exec_receiver.recv().await.expect("event");
            let ExecutionEvent::Order(event) = event else {
                panic!("unexpected event: {event:?}");
            };
            let name = match event {
                OrderEventAny::Accepted(_) => "Accepted",
                OrderEventAny::Canceled(_) => "Canceled",
                other => panic!("unexpected order event: {other:?}"),
            };
            assert_eq!(name, expected);
        }

        for _ in 0..3 {
            binds.recv().await.expect("bind call");
        }
        cancel.cancel();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            run_order_update_stream_for_test(
                &orders,
                exec_sender,
                initial,
                bind,
                || true,
                cancel.clone()
            ),
            controller
        );
    })
    .await
    .expect("loop re-binds and returns once cancelled");

    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        binds_while_live.load(Ordering::SeqCst),
        0,
        "the ended stream must be dropped before the next bind"
    );
    assert!(exec_receiver.try_recv().is_err(), "no further events");
}

#[tokio::test(start_paused = true)]
async fn test_run_order_update_stream_stops_on_cancel() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let (exec_sender, mut exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (_sender, stream) = order_update_channel();
    let (bind, _, calls, _) = bind_queue(Vec::new(), &live);
    let initial = LiveCountedSubscription::new(stream, &live);
    let cancel = CancellationToken::new();

    let controller = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            run_order_update_stream_for_test(
                &orders,
                exec_sender,
                initial,
                bind,
                || true,
                cancel.clone()
            ),
            controller
        );
    })
    .await
    .expect("loop returns once cancelled");

    assert_eq!(calls.load(Ordering::SeqCst), 0, "no re-bind after stop");
    assert!(exec_receiver.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn test_run_order_update_stream_stops_when_stream_ends_on_dead_client() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let (exec_sender, _exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // The stream ends without an error (sender dropped) while the client reports down.
    let (sender, stream) = order_update_channel();
    drop(sender);
    let (_spare_sender, spare) = order_update_channel();
    let (bind, _, calls, _) = bind_queue(vec![Some(spare)], &live);
    let initial = LiveCountedSubscription::new(stream, &live);

    let exit = tokio::time::timeout(
        Duration::from_secs(5),
        run_order_update_stream_for_test(
            &orders,
            exec_sender,
            initial,
            bind,
            || false,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("loop returns on a dead client");

    assert_eq!(exit, OrderUpdateLoopOutcome::TransportShutdown);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no bind on a dead client");
}

#[tokio::test(start_paused = true)]
async fn test_run_order_update_stream_stops_on_shutdown_error() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let (exec_sender, _exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // ibapi 5.0 ends every subscription with `Error::Shutdown` on a bus shutdown
    let (sender, stream) = order_update_channel();
    sender.send(Err(ibapi::Error::Shutdown)).unwrap();
    drop(sender);
    let (_spare_sender, spare) = order_update_channel();
    let (bind, _, calls, _) = bind_queue(vec![Some(spare)], &live);
    let initial = LiveCountedSubscription::new(stream, &live);

    let exit = tokio::time::timeout(
        Duration::from_secs(5),
        run_order_update_stream_for_test(
            &orders,
            exec_sender,
            initial,
            bind,
            || true,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("loop returns on a shutdown error");

    assert_eq!(exit, OrderUpdateLoopOutcome::TransportShutdown);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no bind after a shutdown");
}

#[tokio::test(start_paused = true)]
async fn test_run_order_update_stream_stops_when_bind_fails_with_shutdown() {
    let orders = OrderTracker::new(NATIVE_CLIENT_ID);
    let (exec_sender, _exec_receiver) = tokio::sync::mpsc::unbounded_channel();
    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // The stream errors, so the loop re-binds; the bus then shuts down and every bind fails
    // with `Error::Shutdown`, wrapped in the same `anyhow` context as the production bind.
    let (sender, stream) = order_update_channel();
    sender
        .send(Err(ibapi::Error::Parse(
            0,
            String::new(),
            "empty Action".to_string(),
        )))
        .unwrap();
    drop(sender);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let bind = move || {
        counter.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Err::<LiveCountedSubscription, _>(
            anyhow::Error::from(ibapi::Error::Shutdown)
                .context("Failed to start order update stream"),
        ))
    };
    let initial = LiveCountedSubscription::new(stream, &live);

    let exit = tokio::time::timeout(
        Duration::from_secs(5),
        run_order_update_stream_for_test(
            &orders,
            exec_sender,
            initial,
            bind,
            || true,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("loop returns when the bind fails with a shutdown");

    assert_eq!(exit, OrderUpdateLoopOutcome::TransportShutdown);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "no retry after a bind failed with a shutdown"
    );
}
