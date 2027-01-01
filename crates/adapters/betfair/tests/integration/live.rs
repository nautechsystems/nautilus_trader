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

//! End-to-end seam tests: `ExecTester` -> `RiskEngine` -> `ExecutionEngine` ->
//! `BetfairExecutionClient` -> mock venue -> `AsyncRunner` routing fork -> `Cache`.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nautilus_betfair::common::consts::{
    BETFAIR_CLIENT_ID, METHOD_CANCEL_ORDERS, METHOD_LIST_CURRENT_ORDERS, METHOD_PLACE_ORDERS,
    METHOD_REPLACE_ORDERS,
};
use nautilus_common::{
    actor::DataActor,
    cache::Cache,
    messages::{
        ExecutionEvent,
        execution::{
            ExecutionReport, GenerateFillReportsBuilder, GenerateOrderStatusReports, QueryOrder,
            TradingCommand,
        },
    },
    msgbus::{self, MessagingSwitchboard},
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_live::runner::AsyncRunner;
use nautilus_model::{
    enums::{OrderStatus, PositionSide},
    events::OrderEventAny,
    identifiers::{StrategyId, TradeId, VenueOrderId},
    orders::{Order, OrderAny},
    types::{Price, Quantity},
};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    common::{MockResponseGate, MockState, betting_api_error, load_fixture, load_json_fixture},
    harness,
};

const DEADLINE: Duration = Duration::from_secs(5);

fn order_reached(cache: &Cache, order: &OrderAny, status: OrderStatus) -> bool {
    cache
        .order(&order.client_order_id())
        .is_some_and(|cached| cached.status() == status)
}

async fn wait_for_request_count(state: &MockState, method: &str, expected: usize) {
    nautilus_common::testing::wait_until_async(
        || {
            let methods = state.betting_methods.clone();
            async move {
                methods
                    .lock()
                    .iter()
                    .filter(|candidate| candidate.as_str() == method)
                    .count()
                    >= expected
            }
        },
        DEADLINE,
    )
    .await;
}

fn customer_ref(params: &Value) -> &str {
    let value = params["customerRef"]
        .as_str()
        .expect("mutating request must include customerRef");
    assert_eq!(value.len(), 32);
    assert!(
        value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "customerRef must be lowercase hexadecimal: {value}",
    );
    value
}

fn assert_applied_once_with_identical_retry(state: &MockState, method: &str) -> String {
    let requests: Vec<Value> = state
        .betting_request_params
        .lock()
        .iter()
        .filter(|(candidate, _)| candidate == method)
        .map(|(_, params)| params.clone())
        .collect();
    assert_eq!(requests.len(), 2, "expected one request and one retry");
    assert_eq!(requests[0], requests[1], "retry params must be identical");

    let applied: Vec<Value> = state
        .betting_applied_request_params
        .lock()
        .iter()
        .filter(|(candidate, _)| candidate == method)
        .map(|(_, params)| params.clone())
        .collect();
    assert_eq!(applied, vec![requests[0].clone()]);

    customer_ref(&requests[0]).to_string()
}

fn clear_mutation_observations(state: &MockState) {
    state.betting_methods.lock().clear();
    state.betting_request_params.lock().clear();
    state.betting_applied_request_params.lock().clear();
}

fn set_timeout_report(state: &MockState, method: &str, fixture_path: &str) {
    let fixture = load_fixture(fixture_path);
    let mut response: Value = serde_json::from_str(&fixture).unwrap();
    response["result"]["status"] = Value::String("TIMEOUT".to_string());
    state
        .betting_overrides
        .lock()
        .insert(method.to_string(), response["result"].clone());
}

fn event_count(order: &OrderAny, predicate: impl Fn(&OrderEventAny) -> bool) -> usize {
    order
        .events()
        .iter()
        .filter(|event| predicate(event))
        .count()
}

#[rstest]
#[tokio::test]
async fn harness_builds_and_connects() {
    let h = harness::Harness::build().await;

    h.assert_engine_ready();
    assert!(h.cache().borrow().instrument(&h.instrument_id()).is_some());
}

#[rstest]
#[tokio::test]
async fn submit_routes_to_accepted_in_cache() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;

    assert!(accepted, "order did not reach Accepted via routed events");
    harness::invariants::assert_tracked_used_events(h.routed());
    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::Accepted,
    );
}

#[rstest]
#[tokio::test]
async fn submit_apply_then_lost_response_resolves_from_ocm() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");
    h.mock_state
        .betting_apply_then_status_one_shot_overrides
        .lock()
        .insert(METHOD_PLACE_ORDERS.to_string(), 502);
    h.mock_state.betting_error_overrides.lock().insert(
        METHOD_PLACE_ORDERS.to_string(),
        betting_api_error("NO_SESSION"),
    );

    h.submit_via_risk(&order);
    wait_for_request_count(&h.mock_state, METHOD_PLACE_ORDERS, 2).await;
    h.pump_for(Duration::from_millis(300)).await;

    let request_ref = assert_applied_once_with_identical_retry(&h.mock_state, METHOD_PLACE_ORDERS);
    assert!(!request_ref.is_empty());
    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::Submitted,
    );
    let submitted = h
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(
        event_count(&submitted, |event| matches!(
            event,
            OrderEventAny::Submitted(_)
        )),
        1,
    );
    assert_eq!(
        event_count(&submitted, |event| matches!(
            event,
            OrderEventAny::Accepted(_)
        )),
        0,
    );
    assert_eq!(
        event_count(&submitted, |event| matches!(
            event,
            OrderEventAny::Rejected(_)
        )),
        0,
    );

    h.feeder.feed("stream/ocm_harness_open.json");
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "OCM did not resolve the applied submit");
    h.pump_for(Duration::from_millis(300)).await;

    let accepted_order = h
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(
        event_count(&accepted_order, |event| matches!(
            event,
            OrderEventAny::Accepted(_)
        )),
        1,
    );
    assert_eq!(
        event_count(&accepted_order, |event| matches!(
            event,
            OrderEventAny::Rejected(_)
        )),
        0,
    );
    assert_eq!(
        accepted_order.venue_order_id(),
        Some(VenueOrderId::from("228302937743")),
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        true,
    );
}

#[rstest]
#[tokio::test]
async fn cancel_apply_then_lost_response_resolves_from_ocm() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "setup order did not reach Accepted");
    let setup_ref = h
        .mock_state
        .betting_request_params
        .lock()
        .iter()
        .find(|(method, _)| method == METHOD_PLACE_ORDERS)
        .map(|(_, params)| customer_ref(params).to_string())
        .unwrap();
    clear_mutation_observations(&h.mock_state);
    h.mock_state
        .betting_apply_then_status_one_shot_overrides
        .lock()
        .insert(METHOD_CANCEL_ORDERS.to_string(), 502);
    set_timeout_report(
        &h.mock_state,
        METHOD_CANCEL_ORDERS,
        "rest/betting_cancel_orders_success.json",
    );

    h.cancel_via_execution(&order);
    wait_for_request_count(&h.mock_state, METHOD_CANCEL_ORDERS, 2).await;
    h.pump_for(Duration::from_millis(300)).await;

    let cancel_ref = assert_applied_once_with_identical_retry(&h.mock_state, METHOD_CANCEL_ORDERS);
    assert_ne!(cancel_ref, setup_ref);
    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::PendingCancel,
    );
    let pending = h
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(
        event_count(&pending, |event| matches!(
            event,
            OrderEventAny::CancelRejected(_)
        )),
        0,
    );
    assert_eq!(
        event_count(&pending, |event| matches!(
            event,
            OrderEventAny::Canceled(_)
        )),
        0,
    );

    h.feeder.feed("stream/ocm_harness_cancel.json");
    let canceled = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Canceled)
        })
        .await;
    assert!(canceled, "OCM did not resolve the applied cancel");
    h.pump_for(Duration::from_millis(300)).await;

    let canceled_order = h
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(
        event_count(&canceled_order, |event| matches!(
            event,
            OrderEventAny::Canceled(_)
        )),
        1,
    );
    assert_eq!(
        event_count(&canceled_order, |event| matches!(
            event,
            OrderEventAny::CancelRejected(_)
        )),
        0,
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        false,
    );
}

#[rstest]
#[case::cancel_then_open(false)]
#[case::open_then_cancel(true)]
#[tokio::test]
async fn replace_apply_then_lost_response_resolves_from_ocm(#[case] replacement_open_first: bool) {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "setup order did not reach Accepted");
    let setup_ref = h
        .mock_state
        .betting_request_params
        .lock()
        .iter()
        .find(|(method, _)| method == METHOD_PLACE_ORDERS)
        .map(|(_, params)| customer_ref(params).to_string())
        .unwrap();
    clear_mutation_observations(&h.mock_state);
    h.mock_state
        .betting_apply_then_status_one_shot_overrides
        .lock()
        .insert(METHOD_REPLACE_ORDERS.to_string(), 502);
    set_timeout_report(
        &h.mock_state,
        METHOD_REPLACE_ORDERS,
        "rest/betting_replace_orders_success.json",
    );

    h.modify_via_risk(&order, Some(Price::from("5.0")), None);
    wait_for_request_count(&h.mock_state, METHOD_REPLACE_ORDERS, 2).await;
    h.pump_for(Duration::from_millis(300)).await;

    let replace_ref =
        assert_applied_once_with_identical_retry(&h.mock_state, METHOD_REPLACE_ORDERS);
    assert_ne!(replace_ref, setup_ref);
    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::PendingUpdate,
    );

    if replacement_open_first {
        h.feeder.feed("stream/ocm_harness_replace_open.json");
    } else {
        h.feeder.feed("stream/ocm_harness_cancel.json");
        h.pump_for(Duration::from_millis(300)).await;
        harness::invariants::assert_order_status(
            &h.cache().borrow(),
            &order.client_order_id(),
            OrderStatus::PendingUpdate,
        );
        h.feeder.feed("stream/ocm_harness_replace_open.json");
    }

    let new_venue_order_id = VenueOrderId::from("240808766933");
    let promoted = h
        .pump_until(DEADLINE, |cache| {
            cache
                .order(&order.client_order_id())
                .and_then(|cached| cached.venue_order_id())
                == Some(new_venue_order_id)
        })
        .await;
    assert!(promoted, "replacement OCM did not promote the new bet");

    if replacement_open_first {
        h.feeder.feed("stream/ocm_harness_cancel.json");
        h.pump_for(Duration::from_millis(300)).await;
    }

    let updated = h
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(updated.status(), OrderStatus::Accepted);
    assert_eq!(updated.venue_order_id(), Some(new_venue_order_id));
    assert_eq!(updated.price(), Some(Price::from("5.0")));
    assert_eq!(updated.quantity(), Quantity::from("10.0"));
    assert_eq!(
        event_count(&updated, |event| matches!(event, OrderEventAny::Updated(_))),
        1,
    );
    assert_eq!(
        event_count(&updated, |event| matches!(
            event,
            OrderEventAny::ModifyRejected(_)
        )),
        0,
    );
    assert_eq!(
        event_count(&updated, |event| matches!(
            event,
            OrderEventAny::Canceled(_)
        )),
        0,
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        true,
    );
    harness::invariants::assert_tracked_used_events(h.routed());
}

#[rstest]
#[tokio::test]
async fn replace_filled_stream_before_rest_updates_before_fill() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "setup order did not reach Accepted");

    let waiters = Arc::new(AtomicUsize::new(0));
    let semaphore = Arc::new(tokio::sync::Semaphore::new(0));
    *h.mock_state.betting_response_gate.lock() = Some(MockResponseGate {
        method: METHOD_REPLACE_ORDERS.to_string(),
        waiters: Arc::clone(&waiters),
        semaphore: Arc::clone(&semaphore),
    });

    h.modify_via_risk(&order, Some(Price::from("5.0")), None);
    nautilus_common::testing::wait_until_async(
        || {
            let waiters = Arc::clone(&waiters);
            async move { waiters.load(Ordering::Relaxed) == 1 }
        },
        DEADLINE,
    )
    .await;
    assert_eq!(waiters.load(Ordering::Relaxed), 1);

    h.feeder.feed("stream/ocm_harness_replace_filled.json");
    let filled = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Filled)
        })
        .await;

    semaphore.add_permits(1);
    h.mock_state.betting_response_gate.lock().take();
    assert!(filled, "filled replacement OCM did not close the order");
    h.pump_for(Duration::from_millis(500)).await;
    h.feeder.feed("stream/ocm_harness_replace_filled.json");
    h.pump_for(Duration::from_millis(300)).await;

    harness::invariants::assert_tracked_used_events(h.routed());
    let old_venue_order_id = VenueOrderId::from("228302937743");
    let new_venue_order_id = VenueOrderId::from("240808766933");
    let client_order_id = order.client_order_id();
    let cache = h.cache().borrow();
    let updated = cache.order(&client_order_id).unwrap();
    assert_eq!(updated.status(), OrderStatus::Filled);
    assert_eq!(updated.quantity(), Quantity::from("10.0"));
    assert_eq!(updated.filled_qty(), Quantity::from("10.0"));
    assert_eq!(updated.leaves_qty(), Quantity::zero(1));
    assert_eq!(updated.venue_order_id(), Some(new_venue_order_id));
    assert_eq!(
        updated
            .venue_order_ids()
            .into_iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![old_venue_order_id, new_venue_order_id],
    );
    assert_eq!(
        cache.client_order_id(&old_venue_order_id),
        Some(&client_order_id),
    );
    assert_eq!(
        cache.client_order_id(&new_venue_order_id),
        Some(&client_order_id),
    );

    let events = updated.events();
    let updated_index = events
        .iter()
        .position(|event| matches!(event, OrderEventAny::Updated(_)))
        .expect("replacement must emit OrderUpdated");
    let filled_index = events
        .iter()
        .position(|event| matches!(event, OrderEventAny::Filled(_)))
        .expect("replacement must emit OrderFilled");
    assert!(
        updated_index < filled_index,
        "OrderUpdated must precede the replacement fill",
    );
    assert_eq!(
        event_count(&updated, |event| matches!(event, OrderEventAny::Updated(_))),
        1,
    );
    assert_eq!(
        event_count(&updated, |event| matches!(event, OrderEventAny::Filled(_))),
        1,
    );
    assert_eq!(
        event_count(&updated, |event| matches!(
            event,
            OrderEventAny::ModifyRejected(_)
                | OrderEventAny::Canceled(_)
                | OrderEventAny::Rejected(_)
        )),
        0,
    );
    let fill = events
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .unwrap();
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.venue_order_id, new_venue_order_id);
    assert_eq!(fill.trade_id, TradeId::from("240808766933-10.00"));
    assert_eq!(fill.last_qty, Quantity::from("10.0"));
    assert_eq!(fill.last_px, Price::from("5.0"));
    drop(updated);
    drop(cache);

    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &client_order_id,
        false,
    );
    harness::invariants::assert_own_book_consistent(&h.cache().borrow(), &h.instrument_id());
    h.assert_engine_ready();
}

#[rstest]
#[tokio::test]
async fn tracked_cancel_emits_event_and_shrinks_own_book() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    h.feeder.feed("stream/ocm_harness_cancel.json");
    let canceled = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Canceled)
        })
        .await;
    assert!(canceled, "order did not reach Canceled via routed events");

    harness::invariants::assert_tracked_used_events(h.routed());
    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::Canceled,
    );
    harness::invariants::assert_own_book_consistent(&h.cache().borrow(), &h.instrument_id());
}

#[rstest]
#[tokio::test]
async fn exec_tester_drives_submit_to_accepted() {
    let mut h = harness::Harness::build().await;
    let instrument_id = h.instrument_id();
    let mut tester =
        h.register_exec_tester(StrategyId::from(harness::STRATEGY_ID), Quantity::from("10"));

    tester.on_start().unwrap();
    tester
        .on_quote(&harness::quote(&instrument_id, "3.00", "3.02"))
        .unwrap();

    let accepted = h
        .pump_until(DEADLINE, |cache| {
            cache
                .orders(None, Some(&instrument_id), None, None, None)
                .iter()
                .any(|order| order.status() == OrderStatus::Accepted)
        })
        .await;

    assert!(accepted, "ExecTester-driven order did not reach Accepted");
    harness::invariants::assert_tracked_used_events(h.routed());
}

#[rstest]
#[tokio::test]
async fn tracked_fill_emits_event_and_closes() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    h.feeder.feed("stream/ocm_harness_fill.json");
    let filled = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Filled)
        })
        .await;
    assert!(filled, "order did not reach Filled via routed events");

    harness::invariants::assert_tracked_used_events(h.routed());
    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::Filled,
    );
    harness::invariants::assert_filled_qty(
        &h.cache().borrow(),
        &order.client_order_id(),
        Decimal::from(10),
    );
    harness::invariants::assert_own_book_consistent(&h.cache().borrow(), &h.instrument_id());
}

#[rstest]
#[tokio::test]
async fn external_order_routes_as_report() {
    let mut h = harness::Harness::build().await;

    h.feeder.feed("stream/ocm_harness_external.json");
    let saw_report = h
        .pump_until_routed(DEADLINE, harness::RoutedKind::Report)
        .await;

    assert!(saw_report, "external order did not route as a report");
}

#[rstest]
#[tokio::test]
async fn tracked_partial_then_full_fill_accounts_correctly() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    // Partial fill: 4 of 10, the order stays open and tracked in the own book.
    h.feeder.feed("stream/ocm_harness_partial_fill.json");
    let partial = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::PartiallyFilled)
        })
        .await;
    assert!(partial, "order did not reach PartiallyFilled");
    harness::invariants::assert_filled_qty(
        &h.cache().borrow(),
        &order.client_order_id(),
        Decimal::from(4),
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        true,
    );

    // Completing fill: cumulative 10, the order closes and leaves the book.
    h.feeder.feed("stream/ocm_harness_fill.json");
    let filled = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Filled)
        })
        .await;
    assert!(filled, "order did not reach Filled");

    harness::invariants::assert_tracked_used_events(h.routed());
    harness::invariants::assert_filled_qty(
        &h.cache().borrow(),
        &order.client_order_id(),
        Decimal::from(10),
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        false,
    );
    harness::invariants::assert_own_book_consistent(&h.cache().borrow(), &h.instrument_id());
}

#[rstest]
#[tokio::test]
async fn modify_price_replace_stream_duplicates_do_not_change_order() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    // Price cancel-replace via replaceOrders HTTP: the new bet id comes from the replace
    // fixture's placeInstructionReport, the new price from the modify command.
    h.modify_via_risk(&order, Some(Price::from("5.0")), None);
    let new_venue_order_id = VenueOrderId::from("240808766933");
    let promoted = h
        .pump_until(DEADLINE, |cache| {
            cache
                .order(&order.client_order_id())
                .and_then(|cached| cached.venue_order_id())
                == Some(new_venue_order_id)
        })
        .await;
    assert!(promoted, "order did not promote to the replacement bet id");

    h.feeder.feed("stream/ocm_harness_cancel.json");
    h.feeder.feed("stream/ocm_harness_cancel.json");
    h.feeder.feed("stream/ocm_harness_replace_open.json");
    h.feeder.feed("stream/ocm_harness_replace_open.json");
    h.pump_for(Duration::from_millis(300)).await;

    harness::invariants::assert_tracked_used_events(h.routed());
    let cache = h.cache().borrow();
    let updated = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(updated.venue_order_id(), Some(new_venue_order_id));
    assert_eq!(
        updated
            .venue_order_ids()
            .into_iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![
            VenueOrderId::from("228302937743"),
            VenueOrderId::from("240808766933"),
        ],
    );
    assert_eq!(updated.price(), Some(Price::from("5.0")));
    assert_eq!(updated.quantity(), Quantity::from("10.0"));
    assert_eq!(updated.status(), OrderStatus::Accepted);
    assert_eq!(
        event_count(&updated, |event| matches!(event, OrderEventAny::Updated(_))),
        1,
    );
    assert_eq!(
        event_count(&updated, |event| matches!(event, OrderEventAny::Filled(_))),
        0,
    );
    assert_eq!(
        event_count(&updated, |event| matches!(
            event,
            OrderEventAny::Canceled(_)
        )),
        0,
    );
    assert_eq!(
        event_count(&updated, |event| matches!(
            event,
            OrderEventAny::ModifyRejected(_)
        )),
        0,
    );
    harness::invariants::assert_in_own_book(
        &cache,
        &h.instrument_id(),
        &order.client_order_id(),
        true,
    );
    harness::invariants::assert_own_book_consistent(&cache, &h.instrument_id());
}

#[rstest]
#[case::known_owner(true)]
#[case::venue_only(false)]
#[tokio::test]
async fn late_fill_for_replaced_bet_restores_purged_order(#[case] include_client_order_id: bool) {
    let mut h = harness::Harness::build().await;
    let instrument_id = h.instrument_id();
    let order = harness::sell_limit_order(&instrument_id, "O-1");
    let client_order_id = order.client_order_id();
    let original_bet_id = VenueOrderId::from("228302937743");
    let replacement_bet_id = VenueOrderId::from("240808766933");

    h.submit_via_risk(&order);
    assert!(
        h.pump_until(DEADLINE, |cache| order_reached(
            cache,
            &order,
            OrderStatus::Accepted
        ))
        .await
    );
    h.feeder
        .feed("stream/ocm_harness_replace_cancel_partial_fill.json");
    assert!(
        h.pump_until(DEADLINE, |cache| order_reached(
            cache,
            &order,
            OrderStatus::PartiallyFilled
        ))
        .await
    );
    h.modify_via_risk(&order, Some(Price::from("5")), None);
    assert!(
        h.pump_until(DEADLINE, |cache| {
            cache.order(&client_order_id).unwrap().venue_order_id() == Some(replacement_bet_id)
        })
        .await
    );

    let mut cancel = load_json_fixture("stream/ocm_harness_cancel.json");
    let bet = &mut cancel["oc"][0]["orc"][0]["uo"][0];
    bet["id"] = Value::from(replacement_bet_id.as_str());
    bet["p"] = Value::from(5);
    bet["s"] = Value::from(8);
    bet["sc"] = Value::from(8);
    h.feeder.feed_frame(cancel);
    assert!(
        h.pump_until(DEADLINE, |cache| order_reached(
            cache,
            &order,
            OrderStatus::Canceled
        ))
        .await
    );

    let original_trade_id = {
        let mut cache = h.cache().borrow_mut();
        let order = cache.order_owned(&client_order_id).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("2"));
        let trade_id = *order.trade_ids()[0];
        cache.purge_order(client_order_id, false).unwrap();
        assert_eq!(cache.client_order_id(&original_bet_id), None);
        assert_eq!(cache.client_order_id(&replacement_bet_id), None);
        assert!(!cache.order_exists(&client_order_id));
        trade_id
    };

    let mut response =
        load_json_fixture("rest/list_current_orders_harness_open.json")["result"].clone();
    let bet = &mut response["currentOrders"][0];
    bet.as_object_mut().unwrap().remove("customerOrderRef");
    bet["status"] = Value::from("EXECUTION_COMPLETE");
    bet["sizeMatched"] = Value::from(3);
    bet["sizeRemaining"] = Value::from(0);
    bet["sizeCancelled"] = Value::from(7);
    bet["averagePriceMatched"] = Value::from(3);
    bet["matchedDate"] = Value::from("2021-04-01T00:21:33.000Z");
    h.mock_state
        .betting_overrides
        .lock()
        .insert(METHOD_LIST_CURRENT_ORDERS.to_string(), response);

    let command = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .instrument_id(Some(instrument_id))
        .venue_order_id(Some(original_bet_id))
        .build()
        .unwrap();
    let task = h
        .exec_engine()
        .borrow()
        .get_client(&h.client_id())
        .unwrap()
        .generate_fill_reports_task(&command)
        .unwrap();

    nautilus_common::live::get_runtime()
        .spawn(task.collection)
        .await
        .unwrap();
    let reports = (task.finish)().unwrap();

    let [report] = reports.as_slice() else {
        panic!("expected one incremental fill report, received {reports:?}");
    };

    assert_eq!(report.client_order_id, Some(client_order_id));
    assert_eq!(report.venue_order_id, original_bet_id);
    assert_eq!(report.order_side, order.order_side());
    assert_eq!(report.last_qty, Quantity::from("1"));

    let mut report = report.clone();
    if !include_client_order_id {
        report.client_order_id = None;
    }

    for _ in 0..2 {
        AsyncRunner::handle_exec_event(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
            report.clone(),
        ))));
    }

    let cache = h.cache().borrow();
    let restored = cache.order(&client_order_id).unwrap();
    assert_eq!(restored.strategy_id(), order.strategy_id());
    assert_eq!(restored.status(), OrderStatus::Canceled);
    assert_eq!(restored.filled_qty(), Quantity::from("3"));
    assert_eq!(
        restored.trade_ids(),
        vec![&original_trade_id, &report.trade_id]
    );
    assert_eq!(restored.venue_order_id(), Some(replacement_bet_id));

    let OrderEventAny::Filled(fill) = restored.last_event() else {
        panic!("expected the restored order to end with the late fill");
    };

    assert_eq!(fill.venue_order_id, original_bet_id);
    assert_eq!(
        cache.client_order_id(&original_bet_id),
        Some(&client_order_id)
    );
    assert_eq!(
        cache.client_order_id(&replacement_bet_id),
        Some(&client_order_id)
    );
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);

    let [position] = positions.as_slice() else {
        panic!("expected one open position, found {positions:?}");
    };

    assert_eq!(position.side, PositionSide::Short);
    assert_eq!(position.quantity, Quantity::from("3"));
    assert_eq!(position.event_count(), 2);
}

#[rstest]
#[tokio::test]
async fn replace_cancelled_not_placed_closes_order_once() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");
    h.override_betting_result(
        METHOD_REPLACE_ORDERS,
        "rest/betting_replace_orders_cancelled_not_placed_live.json",
    );

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    h.modify_via_risk(&order, Some(Price::from("2.57")), None);
    let canceled = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Canceled)
        })
        .await;
    assert!(
        canceled,
        "partial replacement failure did not close the order"
    );

    h.feeder.feed("stream/ocm_harness_cancel.json");
    h.feeder.feed("stream/ocm_harness_cancel.json");
    h.pump_for(Duration::from_millis(300)).await;

    let canceled = h
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(canceled.status(), OrderStatus::Canceled);
    assert_eq!(
        canceled.venue_order_id(),
        Some(VenueOrderId::from("228302937743")),
    );
    assert_eq!(canceled.price(), Some(Price::from("3.0")));
    assert_eq!(canceled.quantity(), Quantity::from("10.0"));
    assert_eq!(
        event_count(&canceled, |event| matches!(
            event,
            OrderEventAny::Canceled(_)
        )),
        1,
    );
    assert_eq!(
        event_count(&canceled, |event| matches!(
            event,
            OrderEventAny::Updated(_)
        )),
        0,
    );
    assert_eq!(
        event_count(&canceled, |event| matches!(
            event,
            OrderEventAny::ModifyRejected(_)
        )),
        0,
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        false,
    );
    harness::invariants::assert_own_book_consistent(&h.cache().borrow(), &h.instrument_id());
}

#[rstest]
#[case::rest_first(false)]
#[case::stream_first(true)]
#[tokio::test]
async fn replace_cancelled_not_placed_stays_closed_after_late_partial_fill(
    #[case] old_terminal_first: bool,
) {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");
    h.override_betting_result(
        METHOD_REPLACE_ORDERS,
        "rest/betting_replace_orders_cancelled_not_placed_live.json",
    );

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    if old_terminal_first {
        h.mock_state.betting_response_delays.lock().insert(
            METHOD_REPLACE_ORDERS.to_string(),
            Duration::from_millis(300),
        );
    }
    h.modify_via_risk(&order, Some(Price::from("2.57")), None);
    if old_terminal_first {
        wait_for_request_count(&h.mock_state, METHOD_REPLACE_ORDERS, 1).await;
        h.feeder.feed("stream/ocm_harness_cancel.json");
        h.pump_for(Duration::from_millis(100)).await;
        harness::invariants::assert_order_status(
            &h.cache().borrow(),
            &order.client_order_id(),
            OrderStatus::PendingUpdate,
        );
    }
    let canceled = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Canceled)
        })
        .await;
    assert!(canceled, "replace failure did not cancel the old bet");

    h.feeder
        .feed("stream/ocm_harness_replace_cancel_partial_fill.json");
    h.pump_for(Duration::from_millis(100)).await;
    h.feeder
        .feed("stream/ocm_harness_replace_cancel_with_fill.json");
    h.feeder
        .feed("stream/ocm_harness_replace_cancel_with_fill.json");
    h.pump_for(Duration::from_millis(300)).await;

    let canceled = h
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(canceled.status(), OrderStatus::Canceled);
    assert_eq!(canceled.filled_qty(), Quantity::from("2.0"));
    assert_eq!(canceled.leaves_qty(), Quantity::from("8.0"));
    assert_eq!(
        canceled.venue_order_id(),
        Some(VenueOrderId::from("228302937743")),
    );
    assert_eq!(
        event_count(&canceled, |event| matches!(event, OrderEventAny::Filled(_))),
        1,
    );
    assert_eq!(
        event_count(&canceled, |event| matches!(
            event,
            OrderEventAny::Canceled(_)
        )),
        2,
    );
    assert_eq!(
        event_count(&canceled, |event| matches!(
            event,
            OrderEventAny::Updated(_)
        )),
        0,
    );
    assert_eq!(
        event_count(&canceled, |event| matches!(
            event,
            OrderEventAny::ModifyRejected(_)
        )),
        0,
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        false,
    );
    harness::invariants::assert_own_book_consistent(&h.cache().borrow(), &h.instrument_id());
}

#[rstest]
#[tokio::test]
async fn old_cancel_before_definitive_replace_error_closes_order_once() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");
    let response: Value = serde_json::from_str(&load_fixture(
        "rest/betting_jsonrpc_error_invalid_params_live.json",
    ))
    .unwrap();
    h.mock_state
        .betting_error_overrides
        .lock()
        .insert(METHOD_REPLACE_ORDERS.to_string(), response);
    h.mock_state.betting_response_delays.lock().insert(
        METHOD_REPLACE_ORDERS.to_string(),
        Duration::from_millis(300),
    );

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    h.modify_via_risk(&order, Some(Price::from("5.0")), None);
    wait_for_request_count(&h.mock_state, METHOD_REPLACE_ORDERS, 1).await;
    h.feeder.feed("stream/ocm_harness_cancel.json");
    let canceled = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Canceled)
        })
        .await;
    assert!(
        canceled,
        "old-bet cancel was lost when the replacement request failed"
    );

    h.feeder.feed("stream/ocm_harness_cancel.json");
    h.pump_for(Duration::from_millis(300)).await;

    let canceled = h
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(canceled.status(), OrderStatus::Canceled);
    assert_eq!(
        canceled.venue_order_id(),
        Some(VenueOrderId::from("228302937743")),
    );
    assert_eq!(canceled.price(), Some(Price::from("3.0")));
    assert_eq!(canceled.quantity(), Quantity::from("10.0"));
    assert_eq!(
        event_count(&canceled, |event| matches!(
            event,
            OrderEventAny::Canceled(_)
        )),
        1,
    );
    assert_eq!(
        event_count(&canceled, |event| matches!(
            event,
            OrderEventAny::ModifyRejected(_)
        )),
        0,
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        false,
    );
    harness::invariants::assert_own_book_consistent(&h.cache().borrow(), &h.instrument_id());
}

#[rstest]
#[tokio::test]
async fn ambiguous_replace_stays_pending_through_old_bet_cancel() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    h.mock_state.betting_error_overrides.lock().insert(
        METHOD_REPLACE_ORDERS.to_string(),
        betting_api_error("TIMEOUT_ERROR"),
    );
    h.modify_via_risk(&order, Some(Price::from("5.0")), None);
    let pending = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::PendingUpdate)
        })
        .await;
    assert!(pending, "ambiguous replace did not remain PendingUpdate");

    h.feeder.feed("stream/ocm_harness_cancel.json");
    let canceled = h
        .pump_until(Duration::from_millis(500), |cache| {
            order_reached(cache, &order, OrderStatus::Canceled)
        })
        .await;
    assert!(
        !canceled,
        "old-bet cancel from an ambiguous replace must remain suppressed",
    );

    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::PendingUpdate,
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        true,
    );
}

#[rstest]
#[case::rest_first(false, false)]
#[case::stream_first(true, false)]
#[case::bet_taken_or_lapsed(true, true)]
#[tokio::test]
async fn successful_cancel_resolves_ambiguous_replace(
    #[case] stream_first: bool,
    #[case] bet_taken_or_lapsed: bool,
) {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    h.mock_state.betting_error_overrides.lock().insert(
        METHOD_REPLACE_ORDERS.to_string(),
        betting_api_error("TIMEOUT_ERROR"),
    );
    h.modify_via_risk(&order, Some(Price::from("5.0")), None);
    let pending = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::PendingUpdate)
        })
        .await;
    assert!(pending, "ambiguous replace did not remain PendingUpdate");

    if stream_first {
        h.mock_state
            .betting_response_delays
            .lock()
            .insert(METHOD_CANCEL_ORDERS.to_string(), Duration::from_millis(300));
    }

    if bet_taken_or_lapsed {
        h.override_betting_result(
            METHOD_CANCEL_ORDERS,
            "rest/betting_cancel_orders_bet_taken_or_lapsed.json",
        );
    }
    h.cancel_via_execution(&order);
    wait_for_request_count(&h.mock_state, METHOD_CANCEL_ORDERS, 1).await;

    if stream_first {
        h.feeder.feed("stream/ocm_harness_cancel.json");
        h.pump_for(Duration::from_millis(100)).await;
        harness::invariants::assert_order_status(
            &h.cache().borrow(),
            &order.client_order_id(),
            OrderStatus::PendingCancel,
        );
    } else {
        h.pump_for(Duration::from_millis(100)).await;
        h.feeder.feed("stream/ocm_harness_cancel.json");
    }

    let canceled = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Canceled)
        })
        .await;
    assert!(
        canceled,
        "successful cancel did not resolve pending replace"
    );

    let canceled = h
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(canceled.status(), OrderStatus::Canceled);
    assert_eq!(
        canceled.venue_order_id(),
        Some(VenueOrderId::from("228302937743"))
    );
    assert_eq!(
        event_count(&canceled, |event| matches!(
            event,
            OrderEventAny::Canceled(_)
        )),
        1,
    );
    assert_eq!(
        event_count(&canceled, |event| matches!(
            event,
            OrderEventAny::Updated(_)
        )),
        0,
    );
    assert_eq!(
        event_count(&canceled, |event| matches!(
            event,
            OrderEventAny::ModifyRejected(_) | OrderEventAny::CancelRejected(_)
        )),
        0,
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        false,
    );
    harness::invariants::assert_own_book_consistent(&h.cache().borrow(), &h.instrument_id());
}

#[rstest]
#[case::cancel_then_open(false, false)]
#[case::open_then_cancel(true, false)]
#[case::partial_fill_then_open(false, true)]
#[tokio::test]
async fn ambiguous_replace_accounts_old_fill_across_stream_orderings(
    #[case] replacement_open_first: bool,
    #[case] partial_fill_first: bool,
) {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    h.mock_state.betting_error_overrides.lock().insert(
        METHOD_REPLACE_ORDERS.to_string(),
        betting_api_error("TIMEOUT_ERROR"),
    );
    h.modify_via_risk(&order, Some(Price::from("5.0")), None);
    let pending = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::PendingUpdate)
        })
        .await;
    assert!(pending, "ambiguous replace did not remain PendingUpdate");

    if partial_fill_first {
        h.feeder
            .feed("stream/ocm_harness_replace_cancel_partial_fill.json");
        let filled = h
            .pump_until(DEADLINE, |cache| {
                cache
                    .order(&order.client_order_id())
                    .is_some_and(|cached| cached.filled_qty().as_decimal() == Decimal::from(2))
            })
            .await;
        assert!(filled, "old-bet partial fill was not applied");
        harness::invariants::assert_order_status(
            &h.cache().borrow(),
            &order.client_order_id(),
            OrderStatus::PendingUpdate,
        );
        h.feeder
            .feed("stream/ocm_harness_replace_open_after_fill.json");
    } else if replacement_open_first {
        h.feeder
            .feed("stream/ocm_harness_replace_open_after_fill.json");
        h.feeder
            .feed("stream/ocm_harness_replace_cancel_with_fill.json");
    } else {
        h.feeder
            .feed("stream/ocm_harness_replace_cancel_with_fill.json");
        h.feeder
            .feed("stream/ocm_harness_replace_open_after_fill.json");
    }

    let filled = h
        .pump_until(DEADLINE, |cache| {
            cache.order(&order.client_order_id()).is_some_and(|cached| {
                cached.filled_qty().as_decimal() == Decimal::from(2)
                    && cached.venue_order_id() == Some(VenueOrderId::from("240808766933"))
            })
        })
        .await;
    assert!(filled, "replacement and old-bet fill were not both applied");
    h.feeder
        .feed("stream/ocm_harness_replace_cancel_with_fill.json");
    h.feeder
        .feed("stream/ocm_harness_replace_open_after_fill.json");
    h.pump_for(Duration::from_millis(300)).await;

    let updated = h
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(updated.status(), OrderStatus::PartiallyFilled);
    assert_eq!(updated.quantity(), Quantity::from("10.0"));
    assert_eq!(updated.filled_qty().as_decimal(), Decimal::from(2));
    assert_eq!(updated.leaves_qty(), Quantity::from("8.0"));
    assert_eq!(
        updated.venue_order_id(),
        Some(VenueOrderId::from("240808766933"))
    );
    assert_eq!(
        updated
            .venue_order_ids()
            .into_iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![
            VenueOrderId::from("228302937743"),
            VenueOrderId::from("240808766933"),
        ],
    );
    assert_eq!(
        event_count(&updated, |event| matches!(event, OrderEventAny::Updated(_))),
        1,
    );
    assert_eq!(
        event_count(&updated, |event| matches!(event, OrderEventAny::Filled(_))),
        1,
    );
    assert_eq!(
        event_count(&updated, |event| matches!(
            event,
            OrderEventAny::Canceled(_)
        )),
        0,
    );
    assert_eq!(
        event_count(&updated, |event| matches!(
            event,
            OrderEventAny::ModifyRejected(_)
        )),
        0,
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        true,
    );
    harness::invariants::assert_own_book_consistent(&h.cache().borrow(), &h.instrument_id());
}

#[rstest]
#[tokio::test]
async fn modify_quantity_reduction_updates_qty() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    // Quantity reduction drives a partial cancel. The request reduces 10 to 6 (cancel 4),
    // but the venue cancels only 3 (a fill raced the reduction), so the working quantity is
    // derived from the actual size_cancelled as 10 - 3 = 7, not the requested target of 6.
    h.override_betting_result(
        METHOD_CANCEL_ORDERS,
        "rest/betting_cancel_orders_size_reduction.json",
    );
    h.modify_via_risk(&order, None, Some(Quantity::from("6.0")));
    let reduced = h
        .pump_until(DEADLINE, |cache| {
            cache
                .order(&order.client_order_id())
                .map(|cached| cached.quantity().as_decimal())
                == Some(Decimal::from(7))
        })
        .await;
    assert!(
        reduced,
        "order quantity was not reduced to the size_cancelled-derived 7"
    );

    harness::invariants::assert_tracked_used_events(h.routed());

    let mut snapshot =
        load_json_fixture("rest/list_current_orders_harness_open.json")["result"].clone();
    snapshot["currentOrders"][0]["sizeRemaining"] = Value::from(7);
    snapshot["currentOrders"][0]["sizeCancelled"] = Value::from(3);
    h.mock_state
        .betting_overrides
        .lock()
        .insert(METHOD_LIST_CURRENT_ORDERS.to_string(), snapshot);

    let cmd = QueryOrder::new(
        order.trader_id(),
        Some(*BETFAIR_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(VenueOrderId::from("228302937743")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );
    msgbus::send_trading_command(
        MessagingSwitchboard::exec_engine_queue_execute(),
        TradingCommand::QueryOrder(cmd),
    );
    assert!(
        h.pump_until_routed(DEADLINE, harness::RoutedKind::Report)
            .await
    );

    let cache = h.cache().borrow();
    let updated = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(updated.quantity().as_decimal(), Decimal::from(7));
    assert_eq!(
        updated.venue_order_id(),
        Some(VenueOrderId::from("228302937743"))
    );
    assert_eq!(updated.status(), OrderStatus::Accepted);
}

#[rstest]
#[tokio::test]
async fn reduction_that_closes_the_bet_settles_on_the_reduced_size() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "setup order did not reach Accepted");

    h.mock_state
        .betting_apply_then_status_one_shot_overrides
        .lock()
        .insert(METHOD_CANCEL_ORDERS.to_string(), 502);
    set_timeout_report(
        &h.mock_state,
        METHOD_CANCEL_ORDERS,
        "rest/betting_cancel_orders_success.json",
    );

    h.modify_via_risk(&order, None, Some(Quantity::from("4")));
    wait_for_request_count(&h.mock_state, METHOD_CANCEL_ORDERS, 2).await;
    h.pump_for(Duration::from_millis(300)).await;

    // Cancel the unmatched six after four match
    let mut closed =
        load_json_fixture("rest/list_current_orders_harness_open.json")["result"]["currentOrders"]
            [0]
        .clone();
    closed["status"] = Value::from("EXECUTION_COMPLETE");
    closed["sizeMatched"] = Value::from(4.0);
    closed["averagePriceMatched"] = Value::from(3.0);
    closed["sizeRemaining"] = Value::from(0.0);
    closed["sizeCancelled"] = Value::from(6.0);
    h.mock_state.betting_overrides.lock().insert(
        METHOD_LIST_CURRENT_ORDERS.to_string(),
        serde_json::json!({
            "currentOrders": [closed],
            "moreAvailable": false,
        }),
    );

    h.reconcile_from_venue().await;
    let resolved = h
        .pump_until(DEADLINE, |cache| {
            cache
                .order(&order.client_order_id())
                .is_some_and(|cached| cached.quantity() == Quantity::from("4"))
        })
        .await;
    assert!(resolved, "reconciliation did not apply the lost reduction");

    // Reconcile the terminal record on the following pass
    h.reconcile_from_venue().await;
    h.pump_for(Duration::from_millis(300)).await;

    let cache = h.cache().borrow();
    let settled = cache.order(&order.client_order_id()).unwrap().clone();
    assert_eq!(
        settled.quantity(),
        Quantity::from("4"),
        "the terminal record must not restore the stake the order never had",
    );
    assert_eq!(settled.filled_qty(), Quantity::from("4"));
    assert_eq!(settled.status(), OrderStatus::Filled);
    assert_eq!(
        event_count(&settled, |event| matches!(event, OrderEventAny::Updated(_))),
        1,
        "the reduction must resolve exactly once",
    );
    harness::invariants::assert_own_book_consistent(&cache, &h.instrument_id());
}

#[rstest]
#[tokio::test]
async fn replace_apply_then_lost_response_resolves_from_reconciliation() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "setup order did not reach Accepted");

    h.mock_state
        .betting_apply_then_status_one_shot_overrides
        .lock()
        .insert(METHOD_REPLACE_ORDERS.to_string(), 502);
    set_timeout_report(
        &h.mock_state,
        METHOD_REPLACE_ORDERS,
        "rest/betting_replace_orders_success.json",
    );

    h.modify_via_risk(&order, Some(Price::from("5.0")), None);
    wait_for_request_count(&h.mock_state, METHOD_REPLACE_ORDERS, 2).await;
    h.pump_for(Duration::from_millis(300)).await;

    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::PendingUpdate,
    );

    let old_bet_id = "228302937743";
    let new_bet_id = "240808766933";
    let mut old_leg = load_json_fixture("rest/list_current_orders_harness_canceled.json")["result"]
        ["currentOrders"][0]
        .clone();
    old_leg["betId"] = Value::from(old_bet_id);
    let mut new_leg =
        load_json_fixture("rest/list_current_orders_harness_open.json")["result"]["currentOrders"]
            [0]
        .clone();
    new_leg["betId"] = Value::from(new_bet_id);
    new_leg["priceSize"]["price"] = Value::from(5.0);
    h.mock_state.betting_overrides.lock().insert(
        METHOD_LIST_CURRENT_ORDERS.to_string(),
        serde_json::json!({
            "currentOrders": [old_leg, new_leg],
            "moreAvailable": false,
        }),
    );

    let mass_status = h.reconcile_from_venue().await;
    assert!(
        mass_status.order_reports().is_empty(),
        "the resolving pass must leave the promotion to the direct event: {:?}",
        mass_status.order_reports(),
    );

    let promoted = h
        .pump_until(DEADLINE, |cache| {
            cache
                .order(&order.client_order_id())
                .and_then(|cached| cached.venue_order_id())
                == Some(VenueOrderId::from(new_bet_id))
        })
        .await;
    assert!(promoted, "reconciliation did not promote the replacement");
    h.pump_for(Duration::from_millis(300)).await;

    {
        let cache = h.cache().borrow();
        let updated = cache.order(&order.client_order_id()).unwrap().clone();
        assert_eq!(updated.status(), OrderStatus::Accepted);
        assert_eq!(updated.quantity(), Quantity::from("10"));
        assert_eq!(updated.price(), Some(Price::from("5.0")));
        assert_eq!(
            updated.venue_order_id(),
            Some(VenueOrderId::from(new_bet_id))
        );
        assert_eq!(
            event_count(&updated, |event| matches!(event, OrderEventAny::Updated(_))),
            1,
            "the replace must resolve exactly once",
        );
        assert_eq!(
            event_count(&updated, |event| matches!(
                event,
                OrderEventAny::Canceled(_)
            )),
            0,
            "the superseded leg must not cancel the live order",
        );
        assert_eq!(
            event_count(&updated, |event| matches!(
                event,
                OrderEventAny::Accepted(_)
            )),
            1,
            "resolution must not re-accept the order",
        );
        harness::invariants::assert_tracked_used_events(h.routed());
        harness::invariants::assert_own_book_consistent(&cache, &h.instrument_id());
    }

    let repeated = h.reconcile_from_venue().await;
    let reported_bet_ids: Vec<String> = repeated
        .order_reports()
        .values()
        .map(|report| report.venue_order_id.to_string())
        .collect();
    assert_eq!(reported_bet_ids, vec![new_bet_id.to_string()]);
    h.pump_for(Duration::from_millis(300)).await;

    let settled = h.cache().borrow();
    let settled_order = settled.order(&order.client_order_id()).unwrap().clone();
    assert_eq!(
        event_count(&settled_order, |event| matches!(
            event,
            OrderEventAny::Updated(_)
        )),
        1,
        "a resolved replace must not be promoted again",
    );
    assert_eq!(settled_order.status(), OrderStatus::Accepted);
}

#[rstest]
#[tokio::test]
async fn reduction_apply_then_lost_response_resolves_from_reconciliation() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "setup order did not reach Accepted");

    h.mock_state
        .betting_apply_then_status_one_shot_overrides
        .lock()
        .insert(METHOD_CANCEL_ORDERS.to_string(), 502);
    set_timeout_report(
        &h.mock_state,
        METHOD_CANCEL_ORDERS,
        "rest/betting_cancel_orders_success.json",
    );

    h.modify_via_risk(&order, None, Some(Quantity::from("4")));
    wait_for_request_count(&h.mock_state, METHOD_CANCEL_ORDERS, 2).await;
    h.pump_for(Duration::from_millis(300)).await;

    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::PendingUpdate,
    );
    let inflight = h
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(inflight.quantity(), Quantity::from("10"));
    assert_eq!(
        event_count(&inflight, |event| matches!(
            event,
            OrderEventAny::ModifyRejected(_)
        )),
        0,
    );

    let mut reduced =
        load_json_fixture("rest/list_current_orders_harness_open.json")["result"]["currentOrders"]
            [0]
        .clone();
    reduced["sizeRemaining"] = Value::from(4.0);
    reduced["sizeCancelled"] = Value::from(6.0);
    h.mock_state.betting_overrides.lock().insert(
        METHOD_LIST_CURRENT_ORDERS.to_string(),
        serde_json::json!({
            "currentOrders": [reduced],
            "moreAvailable": false,
        }),
    );

    let mass_status = h.reconcile_from_venue().await;
    assert!(
        mass_status.order_reports().is_empty(),
        "the resolving pass must leave the reduction to the direct event: {:?}",
        mass_status.order_reports(),
    );

    let resolved = h
        .pump_until(DEADLINE, |cache| {
            cache
                .order(&order.client_order_id())
                .is_some_and(|cached| cached.quantity() == Quantity::from("4"))
        })
        .await;
    assert!(resolved, "reconciliation did not apply the lost reduction");
    h.pump_for(Duration::from_millis(300)).await;

    {
        let cache = h.cache().borrow();
        let updated = cache.order(&order.client_order_id()).unwrap().clone();
        assert_eq!(updated.quantity(), Quantity::from("4"));
        assert_eq!(updated.status(), OrderStatus::Accepted);
        assert_eq!(
            updated.venue_order_id(),
            Some(VenueOrderId::from("228302937743"))
        );
        assert_eq!(
            event_count(&updated, |event| matches!(event, OrderEventAny::Updated(_))),
            1,
            "the reduction must resolve exactly once",
        );
        assert_eq!(
            event_count(&updated, |event| matches!(
                event,
                OrderEventAny::ModifyRejected(_)
            )),
            0,
        );
        assert_eq!(
            event_count(&updated, |event| matches!(
                event,
                OrderEventAny::Accepted(_)
            )),
            1,
            "resolution must not re-accept the order",
        );
        harness::invariants::assert_tracked_used_events(h.routed());
        harness::invariants::assert_own_book_consistent(&cache, &h.instrument_id());
    }

    let repeated = h.reconcile_from_venue().await;
    let reports = repeated.order_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports.values().next().unwrap().quantity,
        Quantity::from("4"),
        "the report must carry the reduced size, not the venue's original stake",
    );
    h.pump_for(Duration::from_millis(300)).await;

    let settled = h.cache().borrow();
    let settled_order = settled.order(&order.client_order_id()).unwrap().clone();
    assert_eq!(settled_order.quantity(), Quantity::from("4"));
    assert_eq!(
        event_count(&settled_order, |event| matches!(
            event,
            OrderEventAny::Updated(_)
        )),
        1,
        "a resolved reduction must not update again",
    );
}

#[rstest]
#[tokio::test]
async fn submit_venue_error_rejects_and_stays_out_of_book() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    // The venue rejects the placement: the instruction report fails, so the adapter emits
    // OrderRejected and the order never enters the own order book.
    h.override_betting_result(METHOD_PLACE_ORDERS, "rest/betting_place_order_error.json");
    h.submit_via_risk(&order);
    let rejected = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Rejected)
        })
        .await;
    assert!(rejected, "order did not reach Rejected via routed events");

    harness::invariants::assert_tracked_used_events(h.routed());
    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::Rejected,
    );
    harness::invariants::assert_in_own_book(
        &h.cache().borrow(),
        &h.instrument_id(),
        &order.client_order_id(),
        false,
    );
}

#[rstest]
#[tokio::test]
async fn startup_reconcile_correlates_open_order() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    // Startup reconcile: listCurrentOrders shows the order still open. The report path
    // parses it end-to-end and correlates to the cached order without spurious events.
    h.override_betting_result(
        METHOD_LIST_CURRENT_ORDERS,
        "rest/list_current_orders_harness_open.json",
    );
    let mass_status = h.reconcile_from_venue().await;

    let reports = mass_status.order_reports();
    assert_eq!(reports.len(), 1, "expected one order status report");
    let report = reports.values().next().unwrap();
    assert_eq!(report.venue_order_id, VenueOrderId::from("228302937743"));
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.client_order_id, Some(order.client_order_id()));

    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::Accepted,
    );
    harness::invariants::assert_own_book_consistent(&h.cache().borrow(), &h.instrument_id());
}

#[rstest]
#[tokio::test]
async fn reconcile_applies_canceled_while_pending_cancel() {
    let mut h = harness::Harness::build().await;
    let order = harness::limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    let accepted = h
        .pump_until(DEADLINE, |cache| {
            order_reached(cache, &order, OrderStatus::Accepted)
        })
        .await;
    assert!(accepted, "order did not reach Accepted");

    // Stage the missed cancel: the order is locally PendingCancel, but the live cancel
    // event is withheld (no OCM frame is fed).
    h.mark_pending_cancel(&order, None);
    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::PendingCancel,
    );

    // Reconciliation returns the venue Canceled report for the order's current bet id. A
    // confirmed Canceled is authoritative and applies even while locally PendingCancel.
    h.override_betting_result(
        METHOD_LIST_CURRENT_ORDERS,
        "rest/list_current_orders_harness_canceled.json",
    );
    let mass_status = h.reconcile_from_venue().await;

    let reports = mass_status.order_reports();
    let report = reports.values().next().unwrap();
    assert_eq!(report.order_status, OrderStatus::Canceled);

    harness::invariants::assert_order_status(
        &h.cache().borrow(),
        &order.client_order_id(),
        OrderStatus::Canceled,
    );
    harness::invariants::assert_own_book_consistent(&h.cache().borrow(), &h.instrument_id());
}

#[rstest]
#[case::single_page_manager(false, false)]
#[case::repeated_page_manager(true, false)]
#[case::single_page_engine(false, true)]
#[case::repeated_page_engine(true, true)]
#[tokio::test]
async fn audit_mass_status_uses_coherent_fill_snapshot(
    #[case] repeated_page: bool,
    #[case] use_execution_engine: bool,
) {
    let mut h = harness::Harness::build().await;
    let order = harness::sell_limit_order(&h.instrument_id(), "O-1");
    h.submit_via_risk(&order);
    assert!(
        h.pump_until(DEADLINE, |cache| order_reached(
            cache,
            &order,
            OrderStatus::Accepted
        ))
        .await
    );
    h.feeder.feed("stream/ocm_harness_partial_fill.json");
    assert!(
        h.pump_until(DEADLINE, |cache| {
            cache.order(&order.client_order_id()).unwrap().filled_qty() == Quantity::from("4")
        })
        .await
    );

    let mut snapshot =
        load_json_fixture("rest/list_current_orders_harness_open.json")["result"].clone();
    let summary = &mut snapshot["currentOrders"][0];
    summary["sizeMatched"] = Value::from(8);
    summary["sizeRemaining"] = Value::from(2);
    summary["averagePriceMatched"] = Value::from(3);
    summary["matchedDate"] = Value::from("2021-04-02T09:09:38.000Z");
    h.mock_state
        .betting_overrides
        .lock()
        .insert(METHOD_LIST_CURRENT_ORDERS.to_string(), snapshot.clone());
    if repeated_page {
        let mut first = snapshot.clone();
        first["currentOrders"][0]["sizeMatched"] = Value::from(4);
        first["currentOrders"][0]["sizeRemaining"] = Value::from(6);
        first["moreAvailable"] = Value::Bool(true);
        h.mock_state.betting_response_sequences.lock().insert(
            METHOD_LIST_CURRENT_ORDERS.to_string(),
            VecDeque::from([first, snapshot.clone()]),
        );
    }

    let venue_order_id = VenueOrderId::from("228302937743");

    for attempt in 0..2 {
        let mass_status = h.reconcile_snapshot_from_venue(use_execution_engine).await;
        let report = &mass_status.order_reports()[&venue_order_id];
        assert_eq!(report.filled_qty, Quantity::from("8"));
        assert_eq!(report.avg_px, Some(Decimal::from(3)));
        let fills = mass_status.fill_reports();

        if attempt == 0 {
            assert_eq!(fills[&venue_order_id].len(), 1);
            assert_eq!(fills[&venue_order_id][0].last_qty, Quantity::from("4"));
            assert_eq!(fills[&venue_order_id][0].last_px, Price::from("3"));
        } else {
            assert!(fills.is_empty());
        }

        let cache = h.cache().borrow();
        let actual = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(actual.status(), OrderStatus::PartiallyFilled);
        assert_eq!(actual.quantity(), Quantity::from("10"));
        assert_eq!(actual.filled_qty(), Quantity::from("8"));
        assert_eq!(actual.leaves_qty(), Quantity::from("2"));
        assert_eq!(
            event_count(&actual, |event| matches!(
                event,
                OrderEventAny::FillVoided(_)
            )),
            0
        );
        let positions = cache.positions_open(None, Some(&h.instrument_id()), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].side, PositionSide::Short);
        assert_eq!(positions[0].quantity, Quantity::from("8"));
        assert_eq!(positions[0].avg_px_open, Decimal::from(3));
    }

    let mut corrected = snapshot.clone();
    corrected["currentOrders"][0]["sizeMatched"] = Value::from(6);
    corrected["currentOrders"][0]["sizeVoided"] = Value::from(2);
    h.mock_state
        .betting_overrides
        .lock()
        .insert(METHOD_LIST_CURRENT_ORDERS.to_string(), corrected.clone());

    if repeated_page {
        snapshot["moreAvailable"] = Value::Bool(true);
        h.mock_state.betting_response_sequences.lock().insert(
            METHOD_LIST_CURRENT_ORDERS.to_string(),
            VecDeque::from([snapshot, corrected]),
        );
    }

    for _ in 0..2 {
        let mass_status = h.reconcile_snapshot_from_venue(use_execution_engine).await;
        assert_eq!(
            mass_status.order_reports()[&venue_order_id].filled_qty,
            Quantity::from("6")
        );
        assert!(mass_status.fill_reports().is_empty());
        let cache = h.cache().borrow();
        let actual = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(actual.filled_qty(), Quantity::from("6"));
        assert_eq!(actual.leaves_qty(), Quantity::from("4"));

        let voids = actual
            .events()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::FillVoided(event) => Some(event),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(voids.len(), 1);
        assert_eq!(voids[0].voided_qty, Quantity::from("2"));
        assert_eq!(voids[0].last_px, Price::from("3"));
        let positions = cache.positions_open(None, Some(&h.instrument_id()), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].side, PositionSide::Short);
        assert_eq!(positions[0].quantity, Quantity::from("6"));
        assert_eq!(positions[0].avg_px_open, Decimal::from(3));
    }
}

#[rstest]
#[case::unchanged_manager(false, false)]
#[case::unchanged_engine(false, true)]
#[case::voided_manager(true, false)]
#[case::voided_engine(true, true)]
#[tokio::test]
async fn audit_replaced_bet_preserves_prior_fills(
    #[case] void_successor: bool,
    #[case] use_execution_engine: bool,
) {
    let mut h = harness::Harness::build().await;
    let order = harness::sell_limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    assert!(
        h.pump_until(DEADLINE, |cache| order_reached(
            cache,
            &order,
            OrderStatus::Accepted
        ))
        .await
    );

    // Match 4 of 10 on the original bet, then replace the remaining 6 at a new price.
    h.feeder.feed("stream/ocm_harness_partial_fill.json");
    assert!(
        h.pump_until(DEADLINE, |cache| {
            cache.order(&order.client_order_id()).unwrap().filled_qty() == Quantity::from("4")
        })
        .await
    );
    h.modify_via_risk(&order, Some(Price::from("5")), None);
    assert!(
        h.pump_until(DEADLINE, |cache| {
            cache
                .order(&order.client_order_id())
                .unwrap()
                .venue_order_id()
                == Some(VenueOrderId::from("240808766933"))
        })
        .await
    );

    // Mass status returns both legs of the replacement: the replaced bet
    // (matched 4, cancelled 6) and the live replacement (size 6, matched 2).
    let mut snapshot =
        load_json_fixture("rest/list_current_orders_harness_open.json")["result"].clone();
    let mut old = snapshot["currentOrders"][0].clone();
    old["status"] = Value::from("EXECUTION_COMPLETE");
    old["sizeMatched"] = Value::from(4);
    old["sizeRemaining"] = Value::from(0);
    old["sizeCancelled"] = Value::from(6);
    old["averagePriceMatched"] = Value::from(3);
    let new = &mut snapshot["currentOrders"][0];
    new["betId"] = Value::from("240808766933");
    new["priceSize"]["price"] = Value::from(5);
    new["priceSize"]["size"] = Value::from(6);
    new["sizeMatched"] = Value::from(2);
    new["sizeRemaining"] = Value::from(4);
    new["averagePriceMatched"] = Value::from(5);
    new["placedDate"] = Value::from("2021-04-02T09:08:38.000Z");
    new["matchedDate"] = Value::from("2021-04-02T09:09:38.000Z");
    snapshot["currentOrders"]
        .as_array_mut()
        .unwrap()
        .insert(0, old);
    h.mock_state
        .betting_overrides
        .lock()
        .insert(METHOD_LIST_CURRENT_ORDERS.to_string(), snapshot);

    h.reconcile_snapshot_from_venue(use_execution_engine).await;

    {
        let cache = h.cache().borrow();
        let actual = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(actual.quantity(), Quantity::from("10"));
        assert_eq!(actual.filled_qty(), Quantity::from("6"));
        assert_eq!(actual.leaves_qty(), Quantity::from("4"));
        assert_eq!(
            actual.venue_order_id(),
            Some(VenueOrderId::from("240808766933"))
        );
        assert_eq!(
            event_count(&actual, |event| matches!(
                event,
                OrderEventAny::FillVoided(_)
            )),
            0
        );
    }

    {
        let cache = h.cache().borrow();
        let positions = cache.positions_open(None, Some(&h.instrument_id()), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].side, PositionSide::Short);
        assert_eq!(positions[0].quantity, Quantity::from("6"));
        assert_eq!(
            positions[0].avg_px_open,
            Decimal::from(22) / Decimal::from(6)
        );
    }

    // A repeated identical snapshot stays idempotent.
    h.reconcile_snapshot_from_venue(use_execution_engine).await;

    {
        let cache = h.cache().borrow();
        let actual = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(actual.quantity(), Quantity::from("10"));
        assert_eq!(actual.filled_qty(), Quantity::from("6"));
        assert_eq!(
            event_count(&actual, |event| matches!(
                event,
                OrderEventAny::FillVoided(_)
            )),
            0
        );
    }

    if !void_successor {
        return;
    }

    {
        let mut overrides = h.mock_state.betting_overrides.lock();
        let snapshot = overrides.get_mut(METHOD_LIST_CURRENT_ORDERS).unwrap();
        let successor = &mut snapshot["currentOrders"][1];
        successor["sizeMatched"] = Value::from(1);
        successor["sizeVoided"] = Value::from(1);
    }

    for _ in 0..2 {
        let mass_status = h.reconcile_snapshot_from_venue(use_execution_engine).await;
        let report = &mass_status.order_reports()[&VenueOrderId::from("240808766933")];
        assert_eq!(report.filled_qty, Quantity::from("5"));
        assert_eq!(report.avg_px, Some(Decimal::from(17) / Decimal::from(5)));
        assert!(mass_status.fill_reports().values().all(Vec::is_empty));
        let cache = h.cache().borrow();
        let actual = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(actual.quantity(), Quantity::from("10"));
        assert_eq!(actual.filled_qty(), Quantity::from("5"));
        assert_eq!(actual.leaves_qty(), Quantity::from("5"));

        let voids = actual
            .events()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::FillVoided(event) => Some(event),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(voids.len(), 1);
        assert_eq!(voids[0].voided_qty, Quantity::from("1"));
        assert_eq!(voids[0].last_px, Price::from("5"));
        let positions = cache.positions_open(None, Some(&h.instrument_id()), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].side, PositionSide::Short);
        assert_eq!(positions[0].quantity, Quantity::from("5"));
        assert_eq!(
            positions[0].avg_px_open,
            Decimal::from(17) / Decimal::from(5)
        );
    }
}

#[rstest]
#[case::query_complete(false, false, false, "6", "4", Decimal::from(22) / Decimal::from(6), false)]
#[case::query_promotes(false, false, false, "6", "4", Decimal::from(22) / Decimal::from(6), true)]
#[case::query_promotes_missing_predecessor(true, false, false, "4", "6", Decimal::from(3), true)]
#[case::query_missing_predecessor(true, false, false, "4", "6", Decimal::from(3), false)]
#[case::open_only(false, true, false, "6", "4", Decimal::from(22) / Decimal::from(6), false)]
#[case::time_filtered(false, true, true, "6", "4", Decimal::from(22) / Decimal::from(6), false)]
#[tokio::test]
async fn reports_reflect_replacement_history(
    #[case] omit_predecessor: bool,
    #[case] filtered: bool,
    #[case] time_filtered: bool,
    #[case] expected_filled: &str,
    #[case] expected_leaves: &str,
    #[case] expected_avg: Decimal,
    #[case] pending_replace: bool,
) {
    let mut h = harness::Harness::build().await;
    let order = harness::sell_limit_order(&h.instrument_id(), "O-1");

    h.submit_via_risk(&order);
    assert!(
        h.pump_until(DEADLINE, |cache| order_reached(
            cache,
            &order,
            OrderStatus::Accepted
        ))
        .await
    );

    // Match 4 of 10 on the original bet, then replace the remaining 6 at a new price.
    h.feeder.feed("stream/ocm_harness_partial_fill.json");
    assert!(
        h.pump_until(DEADLINE, |cache| {
            cache.order(&order.client_order_id()).unwrap().filled_qty() == Quantity::from("4")
        })
        .await
    );

    if pending_replace {
        set_timeout_report(
            &h.mock_state,
            METHOD_REPLACE_ORDERS,
            "rest/betting_replace_orders_success.json",
        );
    }

    h.modify_via_risk(&order, Some(Price::from("5")), None);
    if pending_replace {
        wait_for_request_count(&h.mock_state, METHOD_REPLACE_ORDERS, 1).await;
    } else {
        assert!(
            h.pump_until(DEADLINE, |cache| {
                cache
                    .order(&order.client_order_id())
                    .unwrap()
                    .venue_order_id()
                    == Some(VenueOrderId::from("240808766933"))
            })
            .await
        );
    }

    // The query returns both legs of the replacement under the shared customer
    // order ref: the replaced bet (matched 4, cancelled 6) and the live
    // replacement (size 6, matched 2).
    let mut snapshot =
        load_json_fixture("rest/list_current_orders_harness_open.json")["result"].clone();
    let mut old = snapshot["currentOrders"][0].clone();
    old["status"] = Value::from("EXECUTION_COMPLETE");
    old["sizeMatched"] = Value::from(4);
    old["sizeRemaining"] = Value::from(0);
    old["sizeCancelled"] = Value::from(6);
    old["averagePriceMatched"] = Value::from(3);
    let new = &mut snapshot["currentOrders"][0];
    new["betId"] = Value::from("240808766933");
    new["priceSize"]["price"] = Value::from(5);
    new["priceSize"]["size"] = Value::from(6);

    let successor_matched = if pending_replace && omit_predecessor {
        4
    } else {
        2
    };

    new["sizeMatched"] = Value::from(successor_matched);
    new["sizeRemaining"] = Value::from(6 - successor_matched);
    new["averagePriceMatched"] = Value::from(5);
    new["placedDate"] = Value::from("2021-04-02T09:08:38.000Z");
    new["matchedDate"] = Value::from("2021-04-02T09:09:38.000Z");

    if !omit_predecessor {
        snapshot["currentOrders"]
            .as_array_mut()
            .unwrap()
            .insert(0, old);
    }

    if filtered && !time_filtered {
        *h.mock_state.betting_current_orders.lock() =
            Some(snapshot["currentOrders"].as_array().unwrap().clone());
        h.mock_state
            .betting_overrides
            .lock()
            .remove(METHOD_LIST_CURRENT_ORDERS);
    } else {
        h.mock_state
            .betting_overrides
            .lock()
            .insert(METHOD_LIST_CURRENT_ORDERS.to_string(), snapshot);
    }

    if filtered {
        let command = GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            !time_filtered,
            Some(h.instrument_id()),
            time_filtered.then(|| UnixNanos::from(u64::MAX)),
            None,
            None,
            None,
            None,
        );
        h.mock_state.betting_request_params.lock().clear();
        let reports = h.generate_order_status_reports(&command).await;
        let requests: Vec<_> = h
            .mock_state
            .betting_request_params
            .lock()
            .iter()
            .filter(|(method, _)| method == METHOD_LIST_CURRENT_ORDERS)
            .map(|(_, params)| params.clone())
            .collect();
        assert_eq!(
            requests,
            if time_filtered {
                vec![serde_json::json!({"orderProjection": "ALL"})]
            } else {
                vec![
                    serde_json::json!({"orderProjection": "EXECUTABLE", "marketIds": ["1"]}),
                    serde_json::json!({"orderProjection": "ALL", "betIds": ["228302937743"]}),
                ]
            }
        );
        assert_eq!(reports.len(), 1);

        for report in reports {
            h.exec_engine()
                .borrow_mut()
                .reconcile_order_status_report(&report);
        }
    } else {
        let cmd = QueryOrder::new(
            order.trader_id(),
            Some(*BETFAIR_CLIENT_ID),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            Some(VenueOrderId::from("240808766933")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );
        msgbus::send_trading_command(
            MessagingSwitchboard::exec_engine_queue_execute(),
            TradingCommand::QueryOrder(cmd),
        );
        assert!(
            h.pump_until_routed(DEADLINE, harness::RoutedKind::Report)
                .await
        );
    }

    // An incomplete query must preserve cached fills until complete evidence arrives
    let cache = h.cache().borrow();
    let actual = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(actual.quantity(), Quantity::from("10"));
    assert_eq!(actual.filled_qty(), Quantity::from(expected_filled));
    assert_eq!(actual.leaves_qty(), Quantity::from(expected_leaves));
    let positions = cache.positions_open(None, Some(&h.instrument_id()), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].side, PositionSide::Short);
    assert_eq!(positions[0].quantity, Quantity::from(expected_filled));
    assert_eq!(positions[0].avg_px_open, expected_avg);
    assert_eq!(
        event_count(&actual, |event| matches!(
            event,
            OrderEventAny::FillVoided(_)
        )),
        0
    );
}

#[rstest]
#[case::reconnect_before_reduction(false)]
#[case::reconnect_after_reduction(true)]
#[tokio::test]
async fn non_reopened_void_survives_modify_and_reconnect(#[case] reduce_before_reconnect: bool) {
    let mut h = harness::Harness::build().await;
    let order = harness::sell_limit_order(&h.instrument_id(), "O-1");
    let original_id = VenueOrderId::from("228302937743");
    let successor_id = VenueOrderId::from("240808766933");

    h.submit_via_risk(&order);
    assert!(
        h.pump_until(DEADLINE, |cache| order_reached(
            cache,
            &order,
            OrderStatus::Accepted
        ))
        .await
    );
    h.feeder.feed("stream/ocm_harness_fill_six.json");
    assert!(
        h.pump_until(DEADLINE, |cache| cache
            .order(&order.client_order_id())
            .unwrap()
            .filled_qty()
            == Quantity::from("6"))
            .await
    );
    h.feeder.feed("stream/ocm_harness_partial_void.json");
    assert!(
        h.pump_until(DEADLINE, |cache| cache
            .order(&order.client_order_id())
            .unwrap()
            .non_reopened_voided_qty()
            == Quantity::from("2"))
            .await
    );
    assert_non_reopened_void_state(&h, &order, "10", "4", original_id, "3");
    let economic_events =
        order_economic_events(&h.cache().borrow().order(&order.client_order_id()).unwrap());
    h.feeder.feed("stream/ocm_harness_partial_void.json");

    let mut replacement =
        load_json_fixture("rest/betting_replace_orders_success.json")["result"].clone();
    replacement["marketId"] = Value::from("1");
    let report = &mut replacement["instructionReports"][0];
    report["cancelInstructionReport"]["instruction"]["betId"] = Value::from(original_id.as_str());
    report["cancelInstructionReport"]["sizeCancelled"] = Value::from(4);
    report["placeInstructionReport"]["instruction"]["selectionId"] = Value::from(123_456_789);
    report["placeInstructionReport"]["instruction"]["limitOrder"]["size"] = Value::from(4);
    report["placeInstructionReport"]["instruction"]["limitOrder"]["price"] = Value::from(5);
    h.mock_state
        .betting_overrides
        .lock()
        .insert(METHOD_REPLACE_ORDERS.to_string(), replacement);
    h.modify_via_risk(&order, Some(Price::from("5")), None);
    assert!(
        h.pump_until(DEADLINE, |cache| cache
            .order(&order.client_order_id())
            .unwrap()
            .venue_order_id()
            == Some(successor_id))
            .await
    );
    assert_non_reopened_void_state(&h, &order, "10", "4", successor_id, "5");
    h.feeder.feed("stream/ocm_harness_replace_after_void.json");
    h.pump_for(Duration::from_millis(200)).await;
    harness::invariants::assert_tracked_used_events(h.routed());
    assert_non_reopened_void_state(&h, &order, "10", "4", successor_id, "5");

    if reduce_before_reconnect {
        reduce_voided_replacement(&mut h, &order).await;
    }

    set_voided_replacement_snapshot(&h, if reduce_before_reconnect { 2 } else { 4 });
    reconnect_and_route_recovery(&mut h).await;
    assert_non_reopened_void_state(
        &h,
        &order,
        if reduce_before_reconnect { "8" } else { "10" },
        if reduce_before_reconnect { "2" } else { "4" },
        successor_id,
        "5",
    );

    if !reduce_before_reconnect {
        reduce_voided_replacement(&mut h, &order).await;
        set_voided_replacement_snapshot(&h, 2);
    }

    reconnect_and_route_recovery(&mut h).await;
    assert_non_reopened_void_state(&h, &order, "8", "2", successor_id, "5");

    let cache = h.cache().borrow();
    let actual = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(order_economic_events(&actual), economic_events);
    assert_eq!(
        actual
            .venue_order_ids()
            .into_iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![original_id, successor_id]
    );
    assert_eq!(
        event_count(&actual, |event| matches!(event, OrderEventAny::Updated(_))),
        2
    );
    assert_eq!(
        event_count(&actual, |event| matches!(
            event,
            OrderEventAny::Canceled(_) | OrderEventAny::ModifyRejected(_)
        )),
        0
    );
    let requests = h.mock_state.betting_request_params.lock();
    let replace = requests
        .iter()
        .find(|(method, _)| method == METHOD_REPLACE_ORDERS)
        .unwrap();
    assert_eq!(replace.1["instructions"][0]["betId"], original_id.as_str());
    assert_eq!(replace.1["instructions"][0]["newPrice"], "5");
    let reduction = requests
        .iter()
        .find(|(method, _)| method == METHOD_CANCEL_ORDERS)
        .unwrap();
    assert_eq!(
        reduction.1["instructions"][0]["betId"],
        successor_id.as_str()
    );
    assert_eq!(
        serde_json::from_value::<Decimal>(reduction.1["instructions"][0]["sizeReduction"].clone())
            .unwrap(),
        Decimal::from(2),
    );
}

fn order_economic_events(order: &OrderAny) -> Vec<OrderEventAny> {
    order
        .events()
        .into_iter()
        .filter(|event| {
            matches!(
                event,
                OrderEventAny::Filled(_) | OrderEventAny::FillVoided(_)
            )
        })
        .cloned()
        .collect()
}

fn assert_non_reopened_void_state(
    h: &harness::Harness,
    order: &OrderAny,
    quantity: &str,
    leaves: &str,
    venue_order_id: VenueOrderId,
    price: &str,
) {
    let cache = h.cache().borrow();
    let actual = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(actual.quantity(), Quantity::from(quantity));
    assert_eq!(actual.filled_qty(), Quantity::from("4"));
    assert_eq!(actual.voided_qty(), Quantity::from("2"));
    assert_eq!(actual.non_reopened_voided_qty(), Quantity::from("2"));
    assert_eq!(actual.leaves_qty(), Quantity::from(leaves));
    assert_eq!(actual.venue_order_id(), Some(venue_order_id));
    assert_eq!(actual.price(), Some(Price::from(price)));
    assert_eq!(actual.status(), OrderStatus::PartiallyFilled);
    let events = actual.events();

    let fills = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect::<Vec<_>>();

    let voids = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::FillVoided(voided) => Some(voided),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].last_qty, Quantity::from("6"));
    assert_eq!(voids.len(), 1);
    assert_eq!(voids[0].trade_id, fills[0].trade_id);
    assert_eq!(voids[0].venue_order_id, VenueOrderId::from("228302937743"));
    assert_eq!(voids[0].voided_qty, Quantity::from("2"));
    assert_eq!(voids[0].last_px, Price::from("3"));
    assert!(!voids[0].is_reopened);
    let positions = cache.positions_open(None, Some(&h.instrument_id()), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].side, PositionSide::Short);
    assert_eq!(positions[0].quantity, Quantity::from("4"));
    assert_eq!(positions[0].avg_px_open, Decimal::from(3));
    harness::invariants::assert_own_book_consistent(&cache, &h.instrument_id());
}

async fn reduce_voided_replacement(h: &mut harness::Harness, order: &OrderAny) {
    let mut reduction =
        load_json_fixture("rest/betting_cancel_orders_size_reduction.json")["result"].clone();
    reduction["marketId"] = Value::from("1");
    reduction["instructionReports"][0]["instruction"]["betId"] = Value::from("240808766933");
    reduction["instructionReports"][0]["sizeCancelled"] = Value::from(2);
    h.mock_state
        .betting_overrides
        .lock()
        .insert(METHOD_CANCEL_ORDERS.to_string(), reduction);
    h.modify_via_risk(order, None, Some(Quantity::from("8")));
    assert!(
        h.pump_until(DEADLINE, |cache| cache
            .order(&order.client_order_id())
            .unwrap()
            .quantity()
            == Quantity::from("8"))
            .await
    );
    assert_non_reopened_void_state(h, order, "8", "2", VenueOrderId::from("240808766933"), "5");
}

fn set_voided_replacement_snapshot(h: &harness::Harness, remaining: i64) {
    let mut old =
        load_json_fixture("rest/list_current_orders_harness_open.json")["result"]["currentOrders"]
            [0]
        .clone();
    old["status"] = Value::from("EXECUTION_COMPLETE");
    old["sizeMatched"] = Value::from(4);
    old["sizeRemaining"] = Value::from(0);
    old["sizeCancelled"] = Value::from(4);
    old["sizeVoided"] = Value::from(2);
    old["averagePriceMatched"] = Value::from(3);

    // Keep the old leg inside reconnect's fill lookback so recovery also exercises deduplication
    old["matchedDate"] = Value::from(jiff::Timestamp::now().to_string());
    let mut successor = old.clone();
    successor["betId"] = Value::from("240808766933");
    successor["status"] = Value::from("EXECUTABLE");
    successor["priceSize"]["price"] = Value::from(5);
    successor["priceSize"]["size"] = Value::from(4);
    successor["sizeMatched"] = Value::from(0);
    successor["sizeRemaining"] = Value::from(remaining);
    successor["sizeCancelled"] = Value::from(4 - remaining);
    successor["sizeVoided"] = Value::from(0);
    successor["averagePriceMatched"] = Value::from(0);
    successor.as_object_mut().unwrap().remove("matchedDate");
    *h.mock_state.betting_current_orders.lock() = Some(vec![old, successor]);
}

async fn reconnect_and_route_recovery(h: &mut harness::Harness) {
    // Tracked updates use order events; only reconnect recovery emits reports in this scenario
    let reports_before = h
        .routed()
        .iter()
        .filter(|kind| **kind == harness::RoutedKind::Report)
        .count();
    h.feeder.reconnect().await;
    tokio::time::timeout(DEADLINE, async {
        loop {
            h.pump_for(Duration::from_millis(50)).await;
            let reports = h
                .routed()
                .iter()
                .filter(|kind| **kind == harness::RoutedKind::Report)
                .count();

            if reports > reports_before {
                assert_eq!(reports, reports_before + 1);
                return;
            }
        }
    })
    .await
    .expect("reconnect mass status did not reach the execution engine");

    h.assert_engine_ready();
}
