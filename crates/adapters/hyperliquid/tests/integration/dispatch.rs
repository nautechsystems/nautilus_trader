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

//! Integration tests for the Hyperliquid WebSocket execution dispatch.
//!
//! Covers the two-tier routing contract from
//! `docs/developer_guide/adapters.md#tracked-and-external-execution-updates` plus the GH-3827
//! cancel-replace handling:
//!
//! - Tracked orders emit typed [`OrderEventAny`] events (`OrderAccepted`,
//!   `OrderCanceled`, `OrderUpdated`, `OrderFilled`, `OrderExpired`,
//!   `OrderRejected`, `OrderTriggered`).
//! - External / untracked orders fall through to
//!   [`DispatchOutcome::External`] so the caller can forward the raw
//!   [`OrderStatusReport`] / [`FillReport`].
//! - Stale / race legs (replay, cancel-before-accept, cancel leg of a
//!   cancel-replace) return [`DispatchOutcome::Skip`].

use std::sync::Arc;

use nautilus_common::messages::ExecutionEvent;
use nautilus_core::{UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_hyperliquid::websocket::dispatch::{
    DispatchOutcome, WsDispatchState, dispatch_order_event, dispatch_order_fill,
    promote_replacement_from_query,
};
use nautilus_live::{
    ExecutionEventEmitter,
    execution::context::{OrderContext, OrderIdentity},
};
use nautilus_model::{
    enums::{
        AccountType, LiquiditySide, OrderSide, OrderStatus, OrderType, TimeInForce, TriggerType,
    },
    events::OrderEventAny,
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, StrategyId, TradeId, TraderId, VenueOrderId,
    },
    orders::{LimitOrder, Order, OrderAny},
    reports::{FillReport, OrderStatusReport},
    types::{Currency, Money, Price, Quantity},
};
use rstest::rstest;

const INSTRUMENT_ID: &str = "BTC-USD-PERP.HYPERLIQUID";

fn test_emitter() -> (
    ExecutionEventEmitter,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) {
    let clock = get_atomic_clock_realtime();
    let mut emitter = ExecutionEventEmitter::new(
        clock,
        TraderId::from("TESTER-001"),
        account_id(),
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
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    events
}

fn account_id() -> AccountId {
    AccountId::from("HYPERLIQUID-001")
}

fn context(client_order_id: ClientOrderId, order_type: OrderType) -> OrderContext {
    OrderContext {
        identity: OrderIdentity {
            client_order_id,
            strategy_id: StrategyId::from("S-001"),
            instrument_id: InstrumentId::from(INSTRUMENT_ID),
            order_side: OrderSide::Buy,
            order_type,
        },
        quantity: Quantity::from("0.00020"),
        price: Some(Price::from("56730.0")),
        trigger_price: None,
        trigger_type: None,
        time_in_force: TimeInForce::Gtc,
        is_post_only: false,
        is_reduce_only: false,
        is_quote_quantity: false,
    }
}

fn make_status_report(
    client_order_id: Option<&str>,
    venue_order_id: &str,
    status: OrderStatus,
    price: Option<&str>,
    quantity: &str,
) -> OrderStatusReport {
    let mut report = OrderStatusReport::new(
        account_id(),
        InstrumentId::from(INSTRUMENT_ID),
        client_order_id.map(ClientOrderId::new),
        VenueOrderId::new(venue_order_id),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        status,
        Quantity::from(quantity),
        Quantity::from("0"),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(UUID4::new()),
    );

    if let Some(px) = price {
        report = report.with_price(Price::from(px));
    }

    report
}

fn make_fill_report(
    client_order_id: Option<&str>,
    venue_order_id: &str,
    trade_id: &str,
    last_qty: &str,
    last_px: &str,
) -> FillReport {
    FillReport::new(
        account_id(),
        InstrumentId::from(INSTRUMENT_ID),
        VenueOrderId::new(venue_order_id),
        TradeId::new(trade_id),
        OrderSide::Buy,
        Quantity::from(last_qty),
        Price::from(last_px),
        Money::new(0.0, Currency::USD()),
        LiquiditySide::Taker,
        client_order_id.map(ClientOrderId::new),
        None,
        UnixNanos::default(),
        UnixNanos::default(),
        Some(UUID4::new()),
    )
}

fn assert_event_types(events: &[ExecutionEvent], expected: &[&str]) {
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| match e {
            ExecutionEvent::Order(OrderEventAny::Accepted(_)) => "Accepted",
            ExecutionEvent::Order(OrderEventAny::Canceled(_)) => "Canceled",
            ExecutionEvent::Order(OrderEventAny::Updated(_)) => "Updated",
            ExecutionEvent::Order(OrderEventAny::Filled(_)) => "Filled",
            ExecutionEvent::Order(OrderEventAny::Expired(_)) => "Expired",
            ExecutionEvent::Order(OrderEventAny::Rejected(_)) => "Rejected",
            ExecutionEvent::Order(OrderEventAny::Triggered(_)) => "Triggered",
            ExecutionEvent::Order(_) => "OtherOrder",
            ExecutionEvent::OrderAcknowledged(_) => "OrderAcknowledged",
            ExecutionEvent::OrderSubmittedBatch(_) => "OrderSubmittedBatch",
            ExecutionEvent::OrderAcceptedBatch(_) => "OrderAcceptedBatch",
            ExecutionEvent::OrderCanceledBatch(_) => "OrderCanceledBatch",
            ExecutionEvent::Report(_) => "Report",
            ExecutionEvent::Account(_) => "Account",
            ExecutionEvent::Data(_) => "Data",
        })
        .collect();
    assert_eq!(
        kinds, expected,
        "event sequence mismatch: got {kinds:?}, expected {expected:?}",
    );
}

#[rstest]
fn test_dispatch_accepted_tracked_emits_order_accepted() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-001");
    state.register_context(context(cid, OrderType::Limit));

    let report = make_status_report(
        Some("O-001"),
        "v-100",
        OrderStatus::Accepted,
        Some("56730.0"),
        "0.00020",
    );
    let outcome = dispatch_order_event(&report, &state, &emitter, UnixNanos::default());

    assert_eq!(outcome, DispatchOutcome::Tracked);
    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Accepted"]);
    assert_eq!(
        state.cached_venue_order_id(&cid),
        Some(VenueOrderId::new("v-100")),
    );
}

#[rstest]
fn test_dispatch_accepted_external_falls_back() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());

    let report = make_status_report(
        Some("EXT-001"),
        "v-200",
        OrderStatus::Accepted,
        Some("56730.0"),
        "0.00020",
    );
    let outcome = dispatch_order_event(&report, &state, &emitter, UnixNanos::default());

    assert_eq!(outcome, DispatchOutcome::External);
    let events = drain_events(&mut rx);
    // External path emits nothing from dispatch; the caller forwards the report.
    assert!(events.is_empty(), "expected no dispatch-emitted events");
}

#[rstest]
fn test_dispatch_canceled_tracked_synthesizes_accepted_then_canceled() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-002");
    state.register_context(context(cid, OrderType::Limit));

    let report = make_status_report(
        Some("O-002"),
        "v-200",
        OrderStatus::Canceled,
        Some("56730.0"),
        "0.00020",
    );
    let outcome = dispatch_order_event(&report, &state, &emitter, UnixNanos::default());

    assert_eq!(outcome, DispatchOutcome::Tracked);
    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Accepted", "Canceled"]);
    // Terminal cleanup retains the filled-orders marker.
    assert!(state.lookup_context(&cid).is_none());
    assert!(state.filled_orders.contains(&cid));
}

#[rstest]
fn test_dispatch_expired_tracked_synthesizes_accepted_then_expired() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-003");
    state.register_context(context(cid, OrderType::Limit));

    let report = make_status_report(
        Some("O-003"),
        "v-300",
        OrderStatus::Expired,
        Some("56730.0"),
        "0.00020",
    );
    dispatch_order_event(&report, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Accepted", "Expired"]);
    assert!(state.filled_orders.contains(&cid));
}

#[rstest]
#[case::unbound(false)]
#[case::bound(true)]
fn test_dispatch_rejected_tracked_emits_rejected_and_cleans_up(#[case] bound: bool) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-004");
    state.register_context(context(cid, OrderType::Limit));
    if bound {
        state.record_venue_order_id(cid, VenueOrderId::new("v-400"));
        state.insert_accepted(cid);
    }

    let mut report = make_status_report(
        Some("O-004"),
        "v-400",
        OrderStatus::Rejected,
        Some("56730.0"),
        "0.00020",
    );
    report = report.with_cancel_reason("Insufficient margin".to_string());
    let outcome = dispatch_order_event(&report, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    assert_eq!(outcome, DispatchOutcome::Tracked);
    assert_event_types(&events, &["Rejected"]);
    assert!(state.lookup_context(&cid).is_none());
    assert_eq!(state.cached_venue_order_id(&cid), None);
    assert!(state.filled_orders.contains(&cid));
}

#[rstest]
#[case::zero_report_fills("0")]
#[case::positive_report_fills("0.00014")]
fn test_failed_modify_cancels_partially_filled_order(#[case] reported_fills: &str) {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    let cid = ClientOrderId::new("O-PARTIAL-MODIFY");
    let original = VenueOrderId::new("100");
    let spec = context(cid, OrderType::Limit);

    let mut order = OrderAny::Limit(LimitOrder::new(
        emitter.trader_id(),
        spec.identity.strategy_id,
        spec.identity.instrument_id,
        cid,
        spec.identity.order_side,
        spec.quantity,
        spec.price.unwrap(),
        spec.time_in_force,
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
    ));
    state.register_context(spec);
    state.record_venue_order_id(cid, original);
    dispatch_order_fill(
        &make_fill_report(Some(cid.as_str()), "100", "T-PARTIAL", "0.00014", "56730.0"),
        &state,
        &emitter,
        UnixNanos::default(),
    );

    for event in drain_events(&mut rx) {
        let ExecutionEvent::Order(event) = event else {
            panic!("expected order event, received {event:?}");
        };

        order.apply(event).unwrap();
    }

    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    let generation = state.mark_pending_modify(cid, original, order.quantity(), None);
    state.clear_modify_generation(&cid, generation);

    for (venue_order_id, status) in [
        ("101", OrderStatus::Rejected),
        ("100", OrderStatus::Canceled),
    ] {
        let mut report = make_status_report(
            Some(cid.as_str()),
            venue_order_id,
            status,
            Some("56730.0"),
            "0.00020",
        );

        if status == OrderStatus::Rejected {
            report.filled_qty = Quantity::from(reported_fills);
        }

        dispatch_order_event(&report, &state, &emitter, UnixNanos::default());
    }

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Canceled"]);

    for event in events {
        let ExecutionEvent::Order(event) = event else {
            panic!("expected order event, received {event:?}");
        };

        order.apply(event).unwrap();
    }

    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(order.venue_order_id(), Some(original));
    assert_eq!(order.quantity(), Quantity::from("0.00020"));
    assert_eq!(order.filled_qty(), Quantity::from("0.00014"));
    assert_eq!(order.leaves_qty(), Quantity::from("0.00006"));
}

#[rstest]
fn test_dispatch_post_only_rejection_sets_due_post_only() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-POST-REJECT");
    state.register_context(context(cid, OrderType::Limit));

    let report = make_status_report(
        Some("O-POST-REJECT"),
        "v-post-reject",
        OrderStatus::Rejected,
        Some("56730.0"),
        "0.00020",
    )
    .with_post_only(true)
    .with_cancel_reason("Post only order would have immediately matched".to_string());
    dispatch_order_event(&report, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = &events[0] else {
        panic!("expected OrderRejected, received {:?}", events[0]);
    };

    assert_eq!(events.len(), 1);
    assert_eq!(
        rejected.reason,
        "Post only order would have immediately matched",
    );
    assert!(rejected.due_post_only);
}

#[rstest]
fn test_dispatch_passive_ioc_rejection_preserves_venue_reason() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-IOC-REJECT");
    state.register_context(context(cid, OrderType::Limit));

    let report = make_status_report(
        Some("O-IOC-REJECT"),
        "v-ioc-reject",
        OrderStatus::Rejected,
        Some("56730.0"),
        "0.00020",
    )
    .with_cancel_reason("Order could not immediately match against any resting orders".to_string());
    dispatch_order_event(&report, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = &events[0] else {
        panic!("expected OrderRejected, received {:?}", events[0]);
    };

    assert_eq!(events.len(), 1);
    assert_eq!(
        rejected.reason,
        "Order could not immediately match against any resting orders",
    );
    assert!(!rejected.due_post_only);
}

#[rstest]
#[case::stop_limit(OrderType::StopLimit, &["Accepted", "Triggered"])]
#[case::trailing_stop_limit(OrderType::TrailingStopLimit, &["Accepted", "Triggered"])]
#[case::limit_if_touched(OrderType::LimitIfTouched, &["Accepted", "Triggered"])]
#[case::plain_limit_is_ignored(OrderType::Limit, &[])]
fn test_dispatch_triggered_per_order_type(
    #[case] order_type: OrderType,
    #[case] expected: &[&str],
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-005");
    state.register_context(context(cid, order_type));

    let mut report = make_status_report(
        Some("O-005"),
        "v-500",
        OrderStatus::Triggered,
        Some("56730.0"),
        "0.00020",
    );
    report = report.with_trigger_price(Price::from("56700.0"));
    report.trigger_type = Some(TriggerType::LastPrice);
    dispatch_order_event(&report, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    assert_event_types(&events, expected);
}

/// A recovery read replays a trigger the stream already delivered, so only the first `TRIGGERED`
/// emits `OrderTriggered`.
#[rstest]
fn test_dispatch_repeated_triggered_emits_once() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-006");
    state.register_context(context(cid, OrderType::StopLimit));
    let report = make_status_report(
        Some("O-006"),
        "v-600",
        OrderStatus::Triggered,
        Some("56730.0"),
        "0.00020",
    )
    .with_trigger_price(Price::from("56700.0"));

    let first = dispatch_order_event(&report, &state, &emitter, UnixNanos::default());
    let repeat = dispatch_order_event(&report, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    assert_eq!(first, DispatchOutcome::Tracked);
    assert_eq!(repeat, DispatchOutcome::Skip);
    assert_event_types(&events, &["Accepted", "Triggered"]);
}

#[rstest]
fn test_dispatch_fill_tracked_synthesizes_accepted_then_filled() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-007");
    state.register_context(context(cid, OrderType::Limit));

    let fill = make_fill_report(Some("O-007"), "v-700", "trade-1", "0.00020", "56730.0");
    let outcome = dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());

    assert_eq!(outcome, DispatchOutcome::Tracked);
    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Accepted", "Filled"]);

    // Commission currency on the emitted OrderFilled must come from the
    // FillReport so the engine books the fee in the instrument's settlement
    // currency rather than defaulting elsewhere.
    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[1] {
        assert_eq!(filled.currency, Currency::USD());
        assert_eq!(filled.last_qty, Quantity::from("0.00020"));
        assert_eq!(filled.last_px, Price::from("56730.0"));
        assert_eq!(filled.venue_order_id, VenueOrderId::new("v-700"));
    } else {
        panic!("expected OrderEventAny::Filled at index 1");
    }

    // Terminal fill cleans context and records filled marker.
    assert!(state.lookup_context(&cid).is_none());
    assert!(state.filled_orders.contains(&cid));
}

#[rstest]
fn test_dispatch_fill_tracked_partial_then_terminal() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-008");
    state.register_context(context(cid, OrderType::Limit));

    let partial = make_fill_report(Some("O-008"), "v-800", "t-p1", "0.00010", "56730.0");
    let remainder = make_fill_report(Some("O-008"), "v-800", "t-p2", "0.00010", "56730.0");

    dispatch_order_fill(&partial, &state, &emitter, UnixNanos::default());
    dispatch_order_fill(&remainder, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Accepted", "Filled", "Filled"]);
    assert!(state.filled_orders.contains(&cid));
    assert!(state.lookup_context(&cid).is_none());
}

#[rstest]
fn test_dispatch_fill_duplicate_trade_id_is_skipped() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-009");
    // Two submissions with same quantity 0.00040 so the first fill is non-terminal.
    state.register_context(OrderContext {
        quantity: Quantity::from("0.00040"),
        ..context(cid, OrderType::Limit)
    });

    let fill = make_fill_report(Some("O-009"), "v-900", "trade-dup", "0.00010", "56730.0");

    dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());
    // Second dispatch of same trade_id is deduped.
    let outcome = dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());
    assert_eq!(outcome, DispatchOutcome::Tracked);

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Accepted", "Filled"]);
}

#[rstest]
fn test_dispatch_fill_external_falls_back() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());

    let fill = make_fill_report(None, "v-ext", "trade-ext", "0.00020", "56730.0");
    let outcome = dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());
    assert_eq!(outcome, DispatchOutcome::External);
    assert!(drain_events(&mut rx).is_empty());
}

#[rstest]
fn test_dispatch_stale_replay_after_terminal_is_skipped() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-010");
    state.insert_filled(cid);
    state.register_context(context(cid, OrderType::Limit));

    let report = make_status_report(
        Some("O-010"),
        "v-1000",
        OrderStatus::Accepted,
        Some("56730.0"),
        "0.00020",
    );
    let outcome = dispatch_order_event(&report, &state, &emitter, UnixNanos::default());
    assert_eq!(outcome, DispatchOutcome::Skip);
    assert!(drain_events(&mut rx).is_empty());
}

#[rstest]
#[case::new_trade(false, DispatchOutcome::External)]
#[case::duplicate(true, DispatchOutcome::Skip)]
fn test_dispatch_fill_for_terminal_order(
    #[case] already_processed: bool,
    #[case] expected: DispatchOutcome,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-010a");
    state.insert_filled(cid);

    let fill = make_fill_report(
        Some("O-010a"),
        "v-1010",
        "trade-stale",
        "0.00020",
        "56730.0",
    );

    if already_processed {
        state.check_and_insert_trade(fill.trade_id);
    }

    let outcome = dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());

    assert_eq!(outcome, expected);
    assert!(drain_events(&mut rx).is_empty());
}

/// GH-3827: `ACCEPTED(new_voi)` followed by `CANCELED(old_voi)` under the
/// same `client_order_id` must emit a single `OrderUpdated` (with the new
/// venue order id) and suppress the stale cancel.
#[rstest]
fn test_cancel_replace_emits_updated_not_canceled() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-CR-001");
    state.register_context(context(cid, OrderType::Limit));

    // Prime state as if the first ACCEPTED had already flowed through.
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("375273671786"));

    let accepted_new = make_status_report(
        Some("O-CR-001"),
        "375273716474",
        OrderStatus::Accepted,
        Some("53893.0"),
        "0.00020",
    );
    let canceled_old = make_status_report(
        Some("O-CR-001"),
        "375273671786",
        OrderStatus::Canceled,
        Some("56730.0"),
        "0.00020",
    );

    dispatch_order_event(&accepted_new, &state, &emitter, UnixNanos::default());
    let canceled_outcome =
        dispatch_order_event(&canceled_old, &state, &emitter, UnixNanos::default());

    assert_eq!(canceled_outcome, DispatchOutcome::Skip);

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Updated"]);

    // The cached venue_order_id has advanced to the replacement leg.
    assert_eq!(
        state.cached_venue_order_id(&cid),
        Some(VenueOrderId::new("375273716474")),
    );
    // Identity is still tracked (the order was not terminal).
    assert!(state.lookup_context(&cid).is_some());
    // No stale `filled_orders` marker was written for the order.
    assert!(!state.filled_orders.contains(&cid));

    if let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = &events[0] {
        assert_eq!(
            updated.venue_order_id,
            Some(VenueOrderId::new("375273716474"))
        );
        assert_eq!(updated.price, Some(Price::from("53893.0")));
        assert_eq!(updated.quantity, Quantity::from("0.00020"));
    } else {
        panic!("expected OrderEventAny::Updated");
    }
}

/// GH-3827: an `ACCEPTED(new_voi)` that omits `price` must fall back to the
/// cached `OrderContext::price` so the emitted `OrderUpdated` still carries
/// an accurate price. If neither the report nor the context carries a price
/// the dispatch skips the leg rather than emitting an `OrderUpdated` with
/// `None`.
#[rstest]
#[case::report_has_price(
    Some("53893.0"),
    Some(Price::from("56730.0")),
    Some("Updated"),
    Some(Price::from("53893.0"))
)]
#[case::context_fallback(
    None,
    Some(Price::from("56730.0")),
    Some("Updated"),
    Some(Price::from("56730.0"))
)]
#[case::both_missing_is_skipped(None, None, None, None)]
fn test_cancel_replace_price_sources(
    #[case] report_price: Option<&str>,
    #[case] context_price: Option<Price>,
    #[case] expected_event: Option<&str>,
    #[case] expected_updated_price: Option<Price>,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-CR-002");
    state.register_context(OrderContext {
        price: context_price,
        ..context(cid, OrderType::Limit)
    });
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("5000"));

    let accepted_new = make_status_report(
        Some("O-CR-002"),
        "5001",
        OrderStatus::Accepted,
        report_price,
        "0.00020",
    );
    let outcome = dispatch_order_event(&accepted_new, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);

    match expected_event {
        Some(kind) => {
            assert_eq!(outcome, DispatchOutcome::Tracked);
            assert_event_types(&events, &[kind]);
            if let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = &events[0] {
                assert_eq!(updated.venue_order_id, Some(VenueOrderId::new("5001")));
                assert_eq!(updated.price, expected_updated_price);
            } else {
                panic!("expected OrderEventAny::Updated");
            }
        }
        None => {
            // No price anywhere: dispatch must skip rather than emit a bogus Updated.
            assert_eq!(outcome, DispatchOutcome::Skip);
            assert_event_types(&events, &[]);
            // The cached venue_order_id is not advanced on skip, so later
            // events for the old leg still match.
            assert_eq!(
                state.cached_venue_order_id(&cid),
                Some(VenueOrderId::new("5000"))
            );
        }
    }
}

/// GH-3827: a modify that completed via WS (cached `venue_order_id` already
/// advanced) emits `OrderUpdated` even if the modify HTTP call itself
/// failed with a transport error.
#[rstest]
fn test_cancel_replace_recovers_after_timed_out_modify() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-CR-003");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("2222"));

    // Transport-timeout path: no pending marker is set. When the replacement
    // ACCEPTED arrives via WS, the cached-voi mismatch alone drives the
    // OrderUpdated promotion.
    let accepted_new = make_status_report(
        Some("O-CR-003"),
        "3333",
        OrderStatus::Accepted,
        Some("53893.0"),
        "0.00020",
    );
    dispatch_order_event(&accepted_new, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Updated"]);
    if let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = &events[0] {
        assert_eq!(updated.venue_order_id, Some(VenueOrderId::new("3333")));
    }
    assert_eq!(
        state.cached_venue_order_id(&cid),
        Some(VenueOrderId::new("3333"))
    );
}

/// GH-3827: a `CANCELED(old_voi)` arriving before the replacement
/// `ACCEPTED(new_voi)` is suppressed via the pending-modify marker so the
/// later ACCEPTED still routes through the `OrderUpdated` path.
#[rstest]
fn test_cancel_before_accept_is_suppressed() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-CR-004");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("1000"));

    // Successful modify HTTP round-trip populated the pending marker.
    state.mark_pending_modify(
        cid,
        VenueOrderId::new("1000"),
        context(cid, OrderType::Limit).quantity,
        None,
    );

    let canceled_old = make_status_report(
        Some("O-CR-004"),
        "1000",
        OrderStatus::Canceled,
        Some("56730.0"),
        "0.00020",
    );
    let cancel_outcome =
        dispatch_order_event(&canceled_old, &state, &emitter, UnixNanos::default());
    assert_eq!(cancel_outcome, DispatchOutcome::Skip);

    let accepted_new = make_status_report(
        Some("O-CR-004"),
        "2000",
        OrderStatus::Accepted,
        Some("53893.0"),
        "0.00020",
    );
    dispatch_order_event(&accepted_new, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Updated"]);
    // Pending marker cleared on the replacement ACCEPTED; tracked state alive.
    assert!(state.pending_modify(&cid).is_none());
    assert!(state.lookup_context(&cid).is_some());
    assert_eq!(
        state.cached_venue_order_id(&cid),
        Some(VenueOrderId::new("2000"))
    );
}

/// GH-3827: when a modify failed at HTTP level, no pending marker is set, so
/// a later cancel for the unchanged order still emits `OrderCanceled`.
#[rstest]
fn test_cancel_after_failed_modify_still_emits_canceled() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-CR-005");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("9999"));
    // Intentionally no `mark_pending_modify`: the failed modify leaves no
    // state behind.

    let canceled = make_status_report(
        Some("O-CR-005"),
        "9999",
        OrderStatus::Canceled,
        Some("56730.0"),
        "0.00020",
    );
    dispatch_order_event(&canceled, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Canceled"]);
    assert!(state.filled_orders.contains(&cid));
    assert!(state.lookup_context(&cid).is_none());
}

#[rstest]
fn test_partial_fill_status_emits_nothing_from_status_path() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-011");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);

    let report = make_status_report(
        Some("O-011"),
        "v-1100",
        OrderStatus::PartiallyFilled,
        Some("56730.0"),
        "0.00020",
    );
    let outcome = dispatch_order_event(&report, &state, &emitter, UnixNanos::default());
    assert_eq!(outcome, DispatchOutcome::Tracked);
    assert!(drain_events(&mut rx).is_empty());
}

#[rstest]
fn test_filled_status_marker_is_noop_without_fill() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-012");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("v-1200"));

    let report = make_status_report(
        Some("O-012"),
        "v-1200",
        OrderStatus::Filled,
        Some("56730.0"),
        "0.00020",
    );
    let outcome = dispatch_order_event(&report, &state, &emitter, UnixNanos::default());
    assert_eq!(outcome, DispatchOutcome::Tracked);

    // No events from the status-only marker; the fill side emits the actual
    // `OrderFilled` when the matching trade arrives.
    assert!(drain_events(&mut rx).is_empty());

    // `filled_orders` must NOT be set here, otherwise the follow-up fill
    // would be classified as a stale replay and dropped before it can
    // emit OrderFilled.
    assert!(!state.filled_orders.contains(&cid));
    assert!(state.lookup_context(&cid).is_some());
}

#[rstest]
fn test_filled_status_marker_then_fill_emits_filled() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-012a");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("v-1210"));

    let status = make_status_report(
        Some("O-012a"),
        "v-1210",
        OrderStatus::Filled,
        Some("56730.0"),
        "0.00020",
    );
    dispatch_order_event(&status, &state, &emitter, UnixNanos::default());

    // Status-only marker arrived first; the real fill must still be routed.
    let fill = make_fill_report(Some("O-012a"), "v-1210", "trade-012a", "0.00020", "56730.0");
    let outcome = dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());
    assert_eq!(outcome, DispatchOutcome::Tracked);

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Filled"]);
    assert!(state.filled_orders.contains(&cid));
    assert!(state.lookup_context(&cid).is_none());
}

#[rstest]
fn test_accepted_dedup_skips_second_accepted() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-013");
    state.register_context(context(cid, OrderType::Limit));

    let first = make_status_report(
        Some("O-013"),
        "v-1300",
        OrderStatus::Accepted,
        Some("56730.0"),
        "0.00020",
    );
    let second = make_status_report(
        Some("O-013"),
        "v-1300",
        OrderStatus::Accepted,
        Some("56730.0"),
        "0.00020",
    );
    dispatch_order_event(&first, &state, &emitter, UnixNanos::default());
    dispatch_order_event(&second, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Accepted"]);
}

#[rstest]
fn test_report_without_client_order_id_is_external() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());

    let report = make_status_report(
        None,
        "v-1400",
        OrderStatus::Accepted,
        Some("56730.0"),
        "0.00020",
    );
    let outcome = dispatch_order_event(&report, &state, &emitter, UnixNanos::default());
    assert_eq!(outcome, DispatchOutcome::External);
    assert!(drain_events(&mut rx).is_empty());
}

/// GH-4270: a `FillReport` carrying the replacement's new venue order id that
/// arrives when the matching `ACCEPTED(new_voi)` was dropped must itself promote
/// the binding (emit `OrderUpdated`, advance the cached `venue_order_id`, clear the
/// modify marker) and apply (`OrderFilled`). Buffering would strand the fill with
/// no drain site, leaving an undetected naked position.
#[rstest]
fn test_fill_during_pending_modify_promotes_when_accepted_dropped() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-FR-001");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("9000"));
    state.mark_pending_modify(
        cid,
        VenueOrderId::new("9000"),
        context(cid, OrderType::Limit).quantity,
        None,
    );

    // Partial fill on the replacement leg; the ACCEPTED is never delivered
    let fill = make_fill_report(Some("O-FR-001"), "9001", "T-FR-1", "0.00010", "53893.0");
    let outcome = dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());

    assert_eq!(outcome, DispatchOutcome::Tracked);
    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Updated", "Filled"]);
    assert_eq!(state.buffered_fill_count(&cid), 0);
    // The binding advanced to the replacement leg and the modify marker cleared
    assert_eq!(
        state.cached_venue_order_id(&cid),
        Some(VenueOrderId::new("9001")),
    );
    assert!(state.pending_modify(&cid).is_none());

    if let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = &events[0] {
        assert_eq!(updated.venue_order_id, Some(VenueOrderId::new("9001")));
        // OrderUpdated carries the user target total, not the fill quantity
        assert_eq!(updated.quantity, Quantity::from("0.00020"));
    } else {
        panic!("expected OrderEventAny::Updated at index 0");
    }

    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[1] {
        assert_eq!(filled.venue_order_id, VenueOrderId::new("9001"));
        assert_eq!(filled.last_qty, Quantity::from("0.00010"));
        assert_eq!(filled.last_px, Price::from("53893.0"));
    } else {
        panic!("expected OrderEventAny::Filled at index 1");
    }
}

/// GH-4270 (no-fill recovery): when the replacement ACCEPTED is dropped on the
/// WS stream and no fill arrives, a query surfaces the replacement leg
/// (ACCEPTED, new `venue_order_id`) under the same `client_order_id`.
/// `promote_replacement_from_query` promotes the binding (a single `OrderUpdated`)
/// so subsequent modifies/cancels target the live replacement rather than the
/// canceled old leg.
#[rstest]
fn test_query_promotes_inflight_modify_replacement_when_accepted_dropped() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-QR-001");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("9200"));
    // Target absolute total (0.00050) differs from the venue's remaining-only
    // report quantity (0.00020) so the assertion pins the target, not remaining.
    let target_total = Quantity::from("0.00050");
    state.mark_pending_modify(cid, VenueOrderId::new("9200"), target_total, None);

    // Query by cloid surfaces the replacement leg; the ACCEPTED was never
    // delivered and no fill has arrived.
    let report = make_status_report(
        Some("O-QR-001"),
        "9201",
        OrderStatus::Accepted,
        Some("53893.0"),
        "0.00020",
    );
    let promoted = promote_replacement_from_query(&report, &state, &emitter, UnixNanos::default());

    assert!(promoted);
    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Updated"]);
    // The binding advanced to the replacement leg and the modify marker cleared.
    assert_eq!(
        state.cached_venue_order_id(&cid),
        Some(VenueOrderId::new("9201")),
    );
    assert!(state.pending_modify(&cid).is_none());

    if let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = &events[0] {
        assert_eq!(updated.venue_order_id, Some(VenueOrderId::new("9201")));
        // OrderUpdated carries the user target total, not the venue remaining.
        assert_eq!(updated.quantity, target_total);
        assert_eq!(updated.price, Some(Price::from("53893.0")));
    } else {
        panic!("expected OrderEventAny::Updated at index 0");
    }
}

/// A query report whose `venue_order_id` matches the cached one (no cancel-replace)
/// is not promoted; the caller forwards it to the engine unchanged.
#[rstest]
fn test_query_does_not_promote_when_venue_order_id_unchanged() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-QR-002");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("9300"));
    state.mark_pending_modify(
        cid,
        VenueOrderId::new("9300"),
        context(cid, OrderType::Limit).quantity,
        None,
    );

    let report = make_status_report(
        Some("O-QR-002"),
        "9300",
        OrderStatus::Accepted,
        Some("53893.0"),
        "0.00020",
    );
    let promoted = promote_replacement_from_query(&report, &state, &emitter, UnixNanos::default());

    assert!(!promoted);
    assert!(drain_events(&mut rx).is_empty());
    assert_eq!(
        state.cached_venue_order_id(&cid),
        Some(VenueOrderId::new("9300")),
    );
    assert!(state.pending_modify(&cid).is_some());
}

/// GH-4270: when the replacement fill arrives before the ACCEPTED, the fill
/// promotes the binding (`OrderUpdated` then `OrderFilled`). A later replacement
/// ACCEPTED for the same `venue_order_id` is a no-op (no duplicate events).
#[rstest]
fn test_cancel_replace_fill_promotes_then_late_accepted_is_noop() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-FR-002");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("9100"));
    state.mark_pending_modify(
        cid,
        VenueOrderId::new("9100"),
        context(cid, OrderType::Limit).quantity,
        None,
    );

    // Fill arrives first and promotes the binding
    let fill = make_fill_report(Some("O-FR-002"), "9101", "T-FR-2", "0.00020", "53893.0");
    let fill_outcome = dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());
    assert_eq!(fill_outcome, DispatchOutcome::Tracked);

    let events = drain_events(&mut rx);
    // Updated must precede Filled so the engine sees the venue_order_id /
    // quantity advance before the fill is applied.
    assert_event_types(&events, &["Updated", "Filled"]);
    if let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = &events[0] {
        assert_eq!(updated.venue_order_id, Some(VenueOrderId::new("9101")));
    } else {
        panic!("expected OrderEventAny::Updated at index 0");
    }

    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[1] {
        assert_eq!(filled.venue_order_id, VenueOrderId::new("9101"));
        assert_eq!(filled.last_qty, Quantity::from("0.00020"));
        assert_eq!(filled.last_px, Price::from("53893.0"));
    } else {
        panic!("expected OrderEventAny::Filled at index 1");
    }

    assert_eq!(state.buffered_fill_count(&cid), 0);
    assert!(state.pending_modify(&cid).is_none());
    // Fill quantity matched context quantity, so the order is terminal.
    assert!(state.filled_orders.contains(&cid));

    // The late replacement ACCEPTED produces no further events
    let accepted_new = make_status_report(
        Some("O-FR-002"),
        "9101",
        OrderStatus::Accepted,
        Some("53893.0"),
        "0.00020",
    );
    dispatch_order_event(&accepted_new, &state, &emitter, UnixNanos::default());
    assert!(drain_events(&mut rx).is_empty());
}

/// GH-4270: with the replacement ACCEPTED dropped, the first fill on the new
/// leg promotes the binding (one `OrderUpdated`) and subsequent fills reconcile
/// normally, so the engine sees a single `OrderUpdated` followed by the fills in
/// arrival order.
#[rstest]
fn test_cancel_replace_promotes_on_first_fill_then_subsequent() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-FR-MULTI");
    // Two partial fills of 0.00010 each sum to the context quantity, so the
    // second fill takes the order terminal.
    state.register_context(OrderContext {
        quantity: Quantity::from("0.00020"),
        ..context(cid, OrderType::Limit)
    });
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("MULTI-OLD"));
    state.mark_pending_modify(
        cid,
        VenueOrderId::new("MULTI-OLD"),
        Quantity::from("0.00020"),
        None,
    );

    // Two fills land on the new leg; the replacement ACCEPTED is never delivered
    let fill_a = make_fill_report(
        Some("O-FR-MULTI"),
        "MULTI-NEW",
        "T-MULTI-A",
        "0.00010",
        "53800.0",
    );
    let fill_b = make_fill_report(
        Some("O-FR-MULTI"),
        "MULTI-NEW",
        "T-MULTI-B",
        "0.00010",
        "53850.0",
    );
    dispatch_order_fill(&fill_a, &state, &emitter, UnixNanos::default());
    dispatch_order_fill(&fill_b, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    // One Updated (from the first fill's promotion) then both Filled in order.
    // A reversed sequence or a second OrderUpdated would change this.
    assert_event_types(&events, &["Updated", "Filled", "Filled"]);

    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[1] {
        assert_eq!(filled.trade_id, TradeId::new("T-MULTI-A"));
        assert_eq!(filled.last_px, Price::from("53800.0"));
    } else {
        panic!("expected OrderEventAny::Filled at index 1");
    }

    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[2] {
        assert_eq!(filled.trade_id, TradeId::new("T-MULTI-B"));
        assert_eq!(filled.last_px, Price::from("53850.0"));
    } else {
        panic!("expected OrderEventAny::Filled at index 2");
    }

    assert_eq!(state.buffered_fill_count(&cid), 0);
    assert!(state.pending_modify(&cid).is_none());
    // Cumulative fill matched context quantity, so the order went terminal.
    assert!(state.filled_orders.contains(&cid));
}

/// GH-3972: a fill on the OLD leg arriving while a modify is in flight must
/// pass through (`venue_order_id` matches the cached value), since it belongs
/// to the still-current leg.
#[rstest]
fn test_fill_on_cached_voi_passes_through_during_pending_modify() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-FR-003");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("9200"));
    state.mark_pending_modify(
        cid,
        VenueOrderId::new("9200"),
        context(cid, OrderType::Limit).quantity,
        None,
    );

    let fill = make_fill_report(Some("O-FR-003"), "9200", "T-FR-3", "0.00020", "56730.0");
    let outcome = dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());
    assert_eq!(outcome, DispatchOutcome::Tracked);

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Filled"]);
    assert_eq!(state.buffered_fill_count(&cid), 0);
}

#[rstest]
fn test_accepted_for_older_leg_keeps_newer_binding() {
    // Recovery can bind a newer leg before the stream replays an older leg's accept; promoting
    // that accept would move the order back to a leg the venue has already replaced
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-CR-OLDER");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("375273716475"));
    let accepted_older = make_status_report(
        Some("O-CR-OLDER"),
        "375273716474",
        OrderStatus::Accepted,
        Some("53893.0"),
        "0.00020",
    );
    let canceled_older = make_status_report(
        Some("O-CR-OLDER"),
        "375273716474",
        OrderStatus::Canceled,
        Some("53893.0"),
        "0.00020",
    );

    let accepted_outcome =
        dispatch_order_event(&accepted_older, &state, &emitter, UnixNanos::default());
    let canceled_outcome =
        dispatch_order_event(&canceled_older, &state, &emitter, UnixNanos::default());

    assert_eq!(accepted_outcome, DispatchOutcome::Skip);
    assert_eq!(canceled_outcome, DispatchOutcome::Skip);
    assert!(drain_events(&mut rx).is_empty());
    assert_eq!(
        state.cached_venue_order_id(&cid),
        Some(VenueOrderId::new("375273716475")),
    );
    assert!(state.lookup_context(&cid).is_some());
}

#[rstest]
fn test_fill_on_older_leg_does_not_promote_during_pending_modify() {
    // A late fill on a replaced leg arrives while a newer modify is in flight: it must apply as a
    // fill without moving the binding back to the replaced leg or consuming the modify
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-FR-OLDER");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("375273716475"));
    state.mark_pending_modify(
        cid,
        VenueOrderId::new("375273716475"),
        Quantity::from("0.00020"),
        None,
    );
    let fill = make_fill_report(
        Some("O-FR-OLDER"),
        "375273716474",
        "T-OLDER-1",
        "0.00010",
        "56730.0",
    );

    let outcome = dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    assert_eq!(outcome, DispatchOutcome::Tracked);
    assert_event_types(&events, &["Filled"]);

    let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[0] else {
        panic!("expected OrderEventAny::Filled");
    };

    assert_eq!(filled.venue_order_id, VenueOrderId::new("375273716474"));
    assert_eq!(
        state.cached_venue_order_id(&cid),
        Some(VenueOrderId::new("375273716475")),
    );
    assert_eq!(
        state.pending_modify(&cid),
        Some(VenueOrderId::new("375273716475"))
    );
}

/// GH-3972: a stale old-leg fill arriving after the cancel-replace promotion
/// has already advanced the cached VOI must NOT be buffered. Buffering it
/// would strand the fill forever (no further ACCEPTED on this cid would
/// drain it). The pending-modify marker has been cleared by the cancel-
/// replace ACCEPTED, so the buffer guard must not fire on cached-VOI
/// mismatch alone.
#[rstest]
fn test_stale_old_leg_fill_after_cancel_replace_falls_through() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-FR-STALE");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    // Cancel-replace already promoted: cached_voi advanced to the new leg
    // and the pending-modify marker was cleared on the ACCEPTED.
    state.record_venue_order_id(cid, VenueOrderId::new("STALE-NEW"));
    assert!(state.pending_modify(&cid).is_none());

    // A delayed old-leg fill arrives via WS reordering across feeds.
    let fill = make_fill_report(
        Some("O-FR-STALE"),
        "STALE-OLD",
        "T-STALE-1",
        "0.00020",
        "56730.0",
    );
    let outcome = dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());

    assert_eq!(outcome, DispatchOutcome::Tracked);
    assert_eq!(
        state.buffered_fill_count(&cid),
        0,
        "stale old-leg fills must not be buffered (would strand forever)",
    );
    let events = drain_events(&mut rx);
    // Falls through to normal emission with the (now stale) old VOI; the
    // engine rejects on venue_order_id mismatch and reconciliation recovers.
    assert_event_types(&events, &["Filled"]);
    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[0] {
        assert_eq!(filled.venue_order_id, VenueOrderId::new("STALE-OLD"));
    } else {
        panic!("expected OrderEventAny::Filled");
    }
}

/// GH-4270: a price-less context has no resting price to carry on
/// `OrderUpdated`, so a divergent-voi fill cannot promote and falls back to
/// buffering until the replacement `ACCEPTED` arrives. Resting orders always
/// carry a price, so this is a defensive fallback.
#[rstest]
fn test_fill_during_pending_modify_without_price_buffers() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-FR-NOPRICE");
    state.register_context(OrderContext {
        price: None,
        ..context(cid, OrderType::Limit)
    });
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("NP-OLD"));
    state.mark_pending_modify(
        cid,
        VenueOrderId::new("NP-OLD"),
        context(cid, OrderType::Limit).quantity,
        None,
    );

    let fill = make_fill_report(
        Some("O-FR-NOPRICE"),
        "NP-NEW",
        "T-NP-1",
        "0.00020",
        "53893.0",
    );
    let outcome = dispatch_order_fill(&fill, &state, &emitter, UnixNanos::default());

    assert_eq!(outcome, DispatchOutcome::Tracked);
    assert!(drain_events(&mut rx).is_empty());
    assert_eq!(state.buffered_fill_count(&cid), 1);
    // The binding stayed on the old leg and the marker is still armed for the
    // eventual ACCEPTED to drain the buffer.
    assert_eq!(
        state.cached_venue_order_id(&cid),
        Some(VenueOrderId::new("NP-OLD")),
    );
    assert!(state.pending_modify(&cid).is_some());
}

/// GH-3972: terminal cleanup must drop buffered fills so an order whose
/// context has been removed cannot strand a buffered entry.
#[rstest]
fn test_buffered_fills_cleared_on_cleanup_terminal() {
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-FR-004");
    let fill = make_fill_report(Some("O-FR-004"), "9300", "T-FR-4", "0.00020", "56730.0");
    state.buffer_fill(cid, fill);
    assert_eq!(state.buffered_fill_count(&cid), 1);

    state.cleanup_terminal(&cid);
    assert_eq!(state.buffered_fill_count(&cid), 0);
}

/// Stage 5: two rapid modifies under one stable CLOID queue as a chain. Each
/// replacement promotes to `OrderUpdated` carrying its own target quantity, and
/// both old legs' cancels are suppressed, so no spurious `OrderCanceled`
/// reaches the strategy even though the second modify was queued before the
/// first replacement acked.
#[rstest]
fn test_chained_cancel_replace_emits_two_updates_no_spurious_cancel() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-CHAIN-001");
    state.register_context(context(cid, OrderType::Limit));

    // Order accepted at V0
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("9000"));

    // Two rapid modifies fired before either replacement acked; both read the
    // same stale old leg (V0) from cache.
    state.mark_pending_modify(
        cid,
        VenueOrderId::new("9000"),
        Quantity::from("0.00020"),
        None,
    );
    state.mark_pending_modify(
        cid,
        VenueOrderId::new("9000"),
        Quantity::from("0.00030"),
        None,
    );

    let canceled_v0 = make_status_report(
        Some("O-CHAIN-001"),
        "9000",
        OrderStatus::Canceled,
        Some("56730.0"),
        "0.00020",
    );
    let accepted_v1 = make_status_report(
        Some("O-CHAIN-001"),
        "9001",
        OrderStatus::Accepted,
        Some("53000.0"),
        "0.00020",
    );
    let canceled_v1 = make_status_report(
        Some("O-CHAIN-001"),
        "9001",
        OrderStatus::Canceled,
        Some("53000.0"),
        "0.00020",
    );
    let accepted_v2 = make_status_report(
        Some("O-CHAIN-001"),
        "9002",
        OrderStatus::Accepted,
        Some("52000.0"),
        "0.00030",
    );

    // Venue order: CANCELED(V0), ACCEPTED(V1), CANCELED(V1), ACCEPTED(V2)
    let o1 = dispatch_order_event(&canceled_v0, &state, &emitter, UnixNanos::default());
    let o2 = dispatch_order_event(&accepted_v1, &state, &emitter, UnixNanos::default());
    let o3 = dispatch_order_event(&canceled_v1, &state, &emitter, UnixNanos::default());
    let o4 = dispatch_order_event(&accepted_v2, &state, &emitter, UnixNanos::default());

    assert_eq!(o1, DispatchOutcome::Skip); // old leg of first modify
    assert_eq!(o2, DispatchOutcome::Tracked); // first replacement
    assert_eq!(o3, DispatchOutcome::Skip); // old leg of second modify
    assert_eq!(o4, DispatchOutcome::Tracked); // second replacement

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Updated", "Updated"]);

    // Each Updated carries its own target quantity and replacement id
    if let ExecutionEvent::Order(OrderEventAny::Updated(u1)) = &events[0] {
        assert_eq!(u1.venue_order_id, Some(VenueOrderId::new("9001")));
        assert_eq!(u1.quantity, Quantity::from("0.00020"));
    } else {
        panic!("expected OrderEventAny::Updated");
    }

    if let ExecutionEvent::Order(OrderEventAny::Updated(u2)) = &events[1] {
        assert_eq!(u2.venue_order_id, Some(VenueOrderId::new("9002")));
        assert_eq!(u2.quantity, Quantity::from("0.00030"));
    } else {
        panic!("expected OrderEventAny::Updated");
    }

    // Chain drained; cached voi advanced to the final replacement
    assert!(!state.has_pending_modify(&cid));
    assert_eq!(
        state.cached_venue_order_id(&cid),
        Some(VenueOrderId::new("9002")),
    );
    assert!(state.lookup_context(&cid).is_some());
    assert!(!state.filled_orders.contains(&cid));
}

/// Stage 5: once the modify chain drains, a genuine cancel of the live leg is
/// not mistaken for an old-leg cancel and still emits `OrderCanceled`.
#[rstest]
fn test_user_cancel_after_modify_chain_drains_emits_canceled() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("O-CHAIN-002");
    state.register_context(context(cid, OrderType::Limit));
    state.insert_accepted(cid);
    state.record_venue_order_id(cid, VenueOrderId::new("8000"));

    // One modify promotes and drains the chain
    state.mark_pending_modify(
        cid,
        VenueOrderId::new("8000"),
        Quantity::from("0.00020"),
        None,
    );
    let accepted_new = make_status_report(
        Some("O-CHAIN-002"),
        "8001",
        OrderStatus::Accepted,
        Some("53000.0"),
        "0.00020",
    );
    dispatch_order_event(&accepted_new, &state, &emitter, UnixNanos::default());
    assert!(!state.has_pending_modify(&cid));

    // A real user cancel of the current live leg (8001) must emit Canceled
    let canceled_live = make_status_report(
        Some("O-CHAIN-002"),
        "8001",
        OrderStatus::Canceled,
        Some("53000.0"),
        "0.00020",
    );
    let outcome = dispatch_order_event(&canceled_live, &state, &emitter, UnixNanos::default());
    assert_eq!(outcome, DispatchOutcome::Tracked);

    let events = drain_events(&mut rx);
    assert_event_types(&events, &["Updated", "Canceled"]);
}
