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

//! Integration tests for the Kraken Futures WebSocket execution dispatch.
//!
//! Validates the two-tier routing contract from
//! `docs/developer_guide/adapters.md#tracked-and-external-execution-updates`:
//! tracked orders for the futures product (registered at submission via `OrderIdentity`) emit typed
//! [`OrderEventAny`] events; untracked / external orders fall back to
//! [`ExecutionReport`] variants.

use std::sync::Arc;

use nautilus_common::{
    messages::{ExecutionEvent, ExecutionReport},
    msgbus::{self, TypedHandler},
};
use nautilus_core::{AtomicMap, UUID4, UnixNanos};
use nautilus_kraken::{
    common::{
        consts::KRAKEN_CLIENT_ID,
        enums::{KrakenFillType, KrakenFuturesOrderType},
    },
    websocket::{
        dispatch::{self, OrderIdentity, WsDispatchState},
        futures::messages::{
            KrakenFuturesFeed, KrakenFuturesFill, KrakenFuturesFillsDelta, KrakenFuturesOpenOrder,
            KrakenFuturesOpenOrdersCancel, KrakenFuturesOpenOrdersDelta,
        },
    },
};
use nautilus_live::{ExecutionEventEmitter, testing::ExecutionHarness};
use nautilus_model::{
    accounts::{AccountAny, MarginAccount},
    enums::{AccountType, LiquiditySide, OrderSide, OrderStatus, OrderType, TimeInForce},
    events::{
        AccountState, OrderEventAny, OrderEventType,
        order::spec::{OrderCanceledSpec, OrderPendingCancelSpec, OrderPendingUpdateSpec},
    },
    identifiers::{ClientOrderId, InstrumentId, StrategyId, Symbol, TradeId, VenueOrderId},
    instruments::{Instrument, InstrumentAny, crypto_perpetual::CryptoPerpetual},
    orders::{Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
    reports::{FillReport, OrderStatusReport},
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use ustr::Ustr;

use crate::common::{
    account_id, drain_events, empty_instrument_id_map, empty_quantity_map, empty_string_map,
    make_identity, test_emitter,
};

const FUTURES_PRODUCT: &str = "PF_XBTUSD";
const FUTURES_INSTRUMENT_ID: &str = "PF_XBTUSD.KRAKEN";

fn make_futures_perpetual() -> InstrumentAny {
    InstrumentAny::CryptoPerpetual(
        CryptoPerpetual::builder()
            .instrument_id(InstrumentId::from(FUTURES_INSTRUMENT_ID))
            .raw_symbol(Symbol::from(FUTURES_PRODUCT))
            .base_currency(Currency::BTC())
            .quote_currency(Currency::USD())
            .settlement_currency(Currency::USD())
            .is_inverse(false)
            .price_precision(1)
            .size_precision(4)
            .price_increment(Price::from("0.5"))
            .size_increment(Quantity::from("0.0001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

fn instruments_with(instrument: InstrumentAny) -> Arc<AtomicMap<InstrumentId, InstrumentAny>> {
    let map = Arc::new(AtomicMap::new());
    map.insert(instrument.id(), instrument);
    map
}

fn make_open_order(
    qty: Decimal,
    filled: Decimal,
    cli_ord_id: Option<&str>,
    venue_order_id: &str,
) -> KrakenFuturesOpenOrder {
    KrakenFuturesOpenOrder {
        instrument: Ustr::from(FUTURES_PRODUCT),
        time: 0,
        last_update_time: 0,
        qty,
        filled,
        limit_price: Some(dec!(70000)),
        stop_price: None,
        order_type: KrakenFuturesOrderType::Limit,
        order_id: venue_order_id.to_string(),
        cli_ord_id: cli_ord_id.map(str::to_string),
        direction: 0,
        reduce_only: false,
        trigger_signal: None,
    }
}

fn make_open_orders_delta(
    is_cancel: bool,
    reason: Option<&str>,
    qty: Decimal,
    filled: Decimal,
    cli_ord_id: Option<&str>,
    venue_order_id: &str,
) -> KrakenFuturesOpenOrdersDelta {
    KrakenFuturesOpenOrdersDelta {
        feed: KrakenFuturesFeed::OpenOrders,
        order: make_open_order(qty, filled, cli_ord_id, venue_order_id),
        is_cancel,
        reason: reason.map(str::to_string),
    }
}

fn make_open_orders_cancel(
    reason: Option<&str>,
    cli_ord_id: Option<&str>,
    venue_order_id: &str,
) -> KrakenFuturesOpenOrdersCancel {
    KrakenFuturesOpenOrdersCancel {
        feed: KrakenFuturesFeed::OpenOrders,
        order_id: venue_order_id.to_string(),
        cli_ord_id: cli_ord_id.map(str::to_string),
        is_cancel: true,
        reason: reason.map(str::to_string),
    }
}

fn make_fills_delta(
    cli_ord_id: Option<&str>,
    venue_order_id: &str,
    trade_id: &str,
) -> KrakenFuturesFillsDelta {
    make_fills_delta_with_qty(cli_ord_id, venue_order_id, trade_id, dec!(0.0001))
}

fn make_fills_delta_with_qty(
    cli_ord_id: Option<&str>,
    venue_order_id: &str,
    trade_id: &str,
    qty: Decimal,
) -> KrakenFuturesFillsDelta {
    KrakenFuturesFillsDelta {
        feed: KrakenFuturesFeed::Fills,
        username: None,
        fills: vec![KrakenFuturesFill {
            instrument: Some(Ustr::from(FUTURES_PRODUCT)),
            time: 0,
            price: dec!(70000),
            qty,
            remaining_order_qty: None,
            order_id: venue_order_id.to_string(),
            cli_ord_id: cli_ord_id.map(str::to_string),
            fill_id: trade_id.to_string(),
            fill_type: KrakenFillType::Maker,
            buy: true,
            fee_paid: Some(dec!(0.05)),
            fee_currency: Some("USD".to_string()),
        }],
    }
}

/// Drains order events as their types, with the order quantity of an update and the last quantity
/// of a fill.
fn drain_order_quantities(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<(OrderEventType, Option<Quantity>)> {
    drain_events(rx)
        .into_iter()
        .map(|event| match event {
            ExecutionEvent::Order(event) => {
                let quantity = match &event {
                    OrderEventAny::Updated(updated) => Some(updated.quantity),
                    OrderEventAny::Filled(filled) => Some(filled.last_qty),
                    _ => None,
                };
                (event.event_type(), quantity)
            }
            other => panic!("expected an order event, received {other:?}"),
        })
        .collect()
}

#[rstest]
fn test_futures_delta_tracked_emits_order_accepted() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-tracked-1");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );

    let delta = make_open_orders_delta(
        false,
        None,
        dec!(0.0001),
        Decimal::ZERO,
        Some("uuid-tracked-1"),
        "v-1",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(state.emitted_accepted.contains(&cid));
}

#[rstest]
fn test_futures_delta_tracked_cancel_synthesizes_accepted_then_canceled() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-tracked-2");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );

    // Cancel arrives without a prior placement delta (fast cancel race).
    let delta = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0001),
        dec!(0.0),
        Some("uuid-tracked-2"),
        "v-2",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Canceled(_))
    ));
    // Terminal cleanup removed the identity.
    assert!(state.lookup_identity(&cid).is_none());
}

#[rstest]
fn test_futures_delta_fill_driven_cancel_is_skipped() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    state.register_identity(
        ClientOrderId::new("uuid-tracked-3"),
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );

    let delta = make_open_orders_delta(
        true,
        Some("full_fill"),
        dec!(0.0),
        dec!(0.0001),
        Some("uuid-tracked-3"),
        "v-3",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert!(
        events.is_empty(),
        "fill-driven cancel should not emit events"
    );
}

#[rstest]
fn test_futures_fills_delta_tracked_emits_filled_after_synthesized_accepted() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-tracked-4");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );

    let fills = make_fills_delta(Some("uuid-tracked-4"), "v-4", "trade-4");
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));
}

#[rstest]
fn test_futures_fills_delta_external_emits_fill_report() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());

    let fills = make_fills_delta(None, "v-external", "trade-external");
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], ExecutionEvent::Report(_)));
}

#[rstest]
fn test_futures_fills_delta_dedup_skips_duplicate_trade_id() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    state.register_identity(
        ClientOrderId::new("uuid-tracked-5"),
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );

    let fills = make_fills_delta(Some("uuid-tracked-5"), "v-5", "trade-dup");
    let instruments = instruments_with(make_futures_perpetual());
    let truncated = empty_string_map();
    let venue_client = empty_string_map();

    // First dispatch - accepted + filled.
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments,
        &truncated,
        &venue_client,
        account_id(),
        UnixNanos::default(),
    );
    // Second dispatch with the same trade id - must be deduped.
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments,
        &truncated,
        &venue_client,
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(
        events.len(),
        2,
        "second fill should be deduped, not re-emitted",
    );
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));
}

#[rstest]
fn test_futures_open_orders_cancel_tracked_via_venue_client_map() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-tracked-6");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );

    // Simulate a prior delta having populated venue_client_map for v-6 -> cid.
    let venue_client = empty_string_map();
    venue_client.insert("v-6".to_string(), cid);

    let cancel = make_open_orders_cancel(Some("cancelled_by_user"), None, "v-6");
    dispatch::futures::open_orders_cancel(
        &cancel,
        &state,
        &emitter,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &venue_client,
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    // Synthesized Accepted then Canceled.
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Canceled(_))
    ));
    assert!(state.lookup_identity(&cid).is_none());
}

#[rstest]
fn test_futures_open_orders_cancel_external_falls_back_to_report() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());

    // Side caches populated by an earlier delta on the wire (the order is
    // not registered as one we submitted).
    let order_instrument_map = empty_instrument_id_map();
    order_instrument_map.insert(
        "v-ext".to_string(),
        InstrumentId::from(FUTURES_INSTRUMENT_ID),
    );
    let venue_order_qty = empty_quantity_map();
    venue_order_qty.insert("v-ext".to_string(), Quantity::from("0.0001"));

    let cancel = make_open_orders_cancel(Some("cancelled_by_user"), None, "v-ext");
    dispatch::futures::open_orders_cancel(
        &cancel,
        &state,
        &emitter,
        &empty_string_map(),
        &order_instrument_map,
        &empty_string_map(),
        &venue_order_qty,
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], ExecutionEvent::Report(_)));
}

#[rstest]
fn test_futures_open_orders_cancel_fill_driven_skipped() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    state.register_identity(
        ClientOrderId::new("uuid-tracked-7"),
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );

    let cancel = make_open_orders_cancel(Some("partial_fill"), Some("uuid-tracked-7"), "v-7");
    dispatch::futures::open_orders_cancel(
        &cancel,
        &state,
        &emitter,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    assert!(drain_events(&mut rx).is_empty());
}

/// A delta whose venue order ID the model cannot hold reaches neither the side caches nor a route,
/// and a tracked order stays tracked so a later frame or reconciliation can still advance it.
#[rstest]
#[case::tracked_update(false, None, Some("uuid-invalid-1"), false)]
#[case::tracked_cancel(true, Some("cancelled_by_user"), Some("uuid-invalid-1"), false)]
#[case::tracked_partial_fill_removal(true, Some("partial_fill"), Some("uuid-invalid-1"), false)]
#[case::tracked_full_fill_removal(true, Some("full_fill"), Some("uuid-invalid-1"), false)]
#[case::tracked_already_filled(false, None, Some("uuid-invalid-1"), true)]
#[case::external_update(false, None, None, false)]
#[case::external_cancel(true, Some("cancelled_by_user"), None, false)]
#[case::external_partial_fill_removal(true, Some("partial_fill"), None, false)]
fn test_futures_delta_drops_an_invalid_venue_order_id_before_the_side_caches(
    #[case] is_cancel: bool,
    #[case] reason: Option<&str>,
    #[case] cli_ord_id: Option<&str>,
    #[case] already_filled: bool,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-invalid-1");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );

    if already_filled {
        state.insert_filled(cid);
    }
    let order_instrument_map = empty_instrument_id_map();
    let venue_client_map = empty_string_map();
    let venue_order_qty = empty_quantity_map();

    let delta = make_open_orders_delta(
        is_cancel,
        reason,
        dec!(0.0001),
        Decimal::ZERO,
        cli_ord_id,
        "",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &order_instrument_map,
        &venue_client_map,
        &venue_order_qty,
        account_id(),
        UnixNanos::default(),
    );

    assert!(drain_events(&mut rx).is_empty());
    assert!(order_instrument_map.load().is_empty());
    assert!(venue_client_map.load().is_empty());
    assert!(venue_order_qty.load().is_empty());
    assert!(state.lookup_identity(&cid).is_some());
    assert!(!state.emitted_accepted.contains(&cid));
}

/// A valid delta fills the side caches a cancel-only frame reads, and the tracked route reports the
/// ID the delta carried.
#[rstest]
fn test_futures_delta_caches_a_valid_venue_order_id() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-valid-1");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );
    let order_instrument_map = empty_instrument_id_map();
    let venue_client_map = empty_string_map();
    let venue_order_qty = empty_quantity_map();

    let delta = make_open_orders_delta(
        false,
        None,
        dec!(0.0001),
        Decimal::ZERO,
        Some("uuid-valid-1"),
        "v-valid-1",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &order_instrument_map,
        &venue_client_map,
        &venue_order_qty,
        account_id(),
        UnixNanos::default(),
    );

    assert_eq!(
        order_instrument_map.load().get("v-valid-1"),
        Some(&InstrumentId::from(FUTURES_INSTRUMENT_ID))
    );
    assert_eq!(venue_client_map.load().get("v-valid-1"), Some(&cid));
    assert_eq!(
        venue_order_qty.load().get("v-valid-1"),
        Some(&Quantity::from("0.0001"))
    );
    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = &events[0] else {
        panic!("expected Accepted, was {:?}", events[0]);
    };
    assert_eq!(accepted.venue_order_id, VenueOrderId::from("v-valid-1"));
}

/// A cancel delta on the tracked route reports the ID the delta carried.
#[rstest]
fn test_futures_cancel_delta_tracked_reports_the_venue_order_id() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-valid-2");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );

    let delta = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0001),
        Decimal::ZERO,
        Some("uuid-valid-2"),
        "v-valid-2",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 2);
    let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = &events[1] else {
        panic!("expected Canceled, was {:?}", events[1]);
    };
    assert_eq!(
        canceled.venue_order_id,
        Some(VenueOrderId::from("v-valid-2"))
    );
}

/// A cancel-only frame is dropped before routing, so an invalid ID can neither cancel a tracked
/// order nor report an external one.
#[rstest]
#[case::tracked(Some("uuid-invalid-2"))]
#[case::external(None)]
fn test_futures_open_orders_cancel_drops_an_invalid_venue_order_id(
    #[case] cli_ord_id: Option<&str>,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-invalid-2");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );

    let cancel = make_open_orders_cancel(Some("cancelled_by_user"), cli_ord_id, "");
    dispatch::futures::open_orders_cancel(
        &cancel,
        &state,
        &emitter,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    assert!(drain_events(&mut rx).is_empty());
    assert!(state.lookup_identity(&cid).is_some());
}

/// A fill with an invalid venue order ID is dropped on its own, and its sibling in the frame still
/// reports.
#[rstest]
fn test_futures_fills_delta_keeps_the_sibling_of_an_invalid_venue_order_id() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());

    let mut fills = make_fills_delta(None, "", "trade-invalid");
    let sibling = make_fills_delta(None, "v-sibling", "trade-sibling");
    fills.fills.extend(sibling.fills);
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    let ExecutionEvent::Report(ExecutionReport::Fill(report)) = &events[0] else {
        panic!("expected a fill report, was {:?}", events[0]);
    };
    assert_eq!(report.venue_order_id, VenueOrderId::from("v-sibling"));
    assert_eq!(report.trade_id, TradeId::from("trade-sibling"));
}

/// An open-orders delta echoing a client order id that is not a valid id, which another tool on
/// the account may send, reports the order by its venue order id with no client order id.
#[rstest]
#[case::update_empty(false, None, "")]
#[case::update_blank(false, None, "   ")]
#[case::update_non_ascii(false, None, "ordre-\u{e9}t\u{e9}")]
#[case::cancel_delta_empty(true, Some("cancelled_by_user"), "")]
#[case::cancel_delta_blank(true, Some("cancelled_by_user"), "   ")]
#[case::cancel_delta_non_ascii(true, Some("cancelled_by_user"), "ordre-\u{e9}t\u{e9}")]
fn test_futures_delta_reports_an_invalid_client_order_id_as_absent(
    #[case] is_cancel: bool,
    #[case] reason: Option<&str>,
    #[case] cli_ord_id: &str,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let venue_client_map = empty_string_map();

    let delta = make_open_orders_delta(
        is_cancel,
        reason,
        dec!(0.0001),
        Decimal::ZERO,
        Some(cli_ord_id),
        "v-invalid-echo",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_instrument_id_map(),
        &venue_client_map,
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1, "{events:?}");
    let ExecutionEvent::Report(ExecutionReport::Order(report)) = &events[0] else {
        panic!("expected an order status report, was {:?}", events[0]);
    };
    assert_eq!(report.client_order_id, None);
    assert_eq!(report.venue_order_id, VenueOrderId::from("v-invalid-echo"));
    assert!(venue_client_map.load().is_empty());
}

/// A cancel-only frame echoing a client order id that is not a valid id names its order by the
/// venue order id alone: a tracked order found through its venue order id is canceled, and an
/// external order reports with no client order id.
#[rstest]
#[case::tracked_empty("", true)]
#[case::tracked_blank("   ", true)]
#[case::tracked_non_ascii("ordre-\u{e9}t\u{e9}", true)]
#[case::external_empty("", false)]
#[case::external_blank("   ", false)]
#[case::external_non_ascii("ordre-\u{e9}t\u{e9}", false)]
fn test_futures_open_orders_cancel_treats_an_invalid_client_order_id_as_absent(
    #[case] cli_ord_id: &str,
    #[case] tracked: bool,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-cancel-echo");
    let venue_client_map = empty_string_map();
    let order_instrument_map = empty_instrument_id_map();
    let venue_order_qty = empty_quantity_map();

    if tracked {
        state.register_identity(
            cid,
            make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
        );
        venue_client_map.insert("v-cancel-echo".to_string(), cid);
    } else {
        order_instrument_map.insert(
            "v-cancel-echo".to_string(),
            InstrumentId::from(FUTURES_INSTRUMENT_ID),
        );
        venue_order_qty.insert("v-cancel-echo".to_string(), Quantity::from("0.0001"));
    }

    let cancel =
        make_open_orders_cancel(Some("cancelled_by_user"), Some(cli_ord_id), "v-cancel-echo");
    dispatch::futures::open_orders_cancel(
        &cancel,
        &state,
        &emitter,
        &empty_string_map(),
        &order_instrument_map,
        &venue_client_map,
        &venue_order_qty,
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    if tracked {
        assert_eq!(events.len(), 2, "{events:?}");
        let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = &events[1] else {
            panic!("expected OrderCanceled, was {:?}", events[1]);
        };
        assert_eq!(canceled.client_order_id, cid);
    } else {
        assert_eq!(events.len(), 1, "{events:?}");
        let ExecutionEvent::Report(ExecutionReport::Order(report)) = &events[0] else {
            panic!("expected an order status report, was {:?}", events[0]);
        };
        assert_eq!(report.client_order_id, None);
        assert_eq!(report.venue_order_id, VenueOrderId::from("v-cancel-echo"));
    }
}

/// A fill with a fill id that is not a valid trade id is dropped on its own, and its sibling in
/// the frame still reports.
#[rstest]
#[case::empty("")]
#[case::blank("   ")]
fn test_futures_fills_delta_keeps_the_sibling_of_an_invalid_fill_id(#[case] fill_id: &str) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());

    let mut fills = make_fills_delta(None, "v-invalid-fill", fill_id);
    let sibling = make_fills_delta(None, "v-sibling", "trade-sibling");
    fills.fills.extend(sibling.fills);
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1, "{events:?}");
    let ExecutionEvent::Report(ExecutionReport::Fill(report)) = &events[0] else {
        panic!("expected a fill report, was {:?}", events[0]);
    };
    assert_eq!(report.trade_id, TradeId::from("trade-sibling"));
}

/// A fill echoing a client order id that is not a valid id names its order by the venue order id
/// alone: an external order reports with no client order id, and a tracked order found through
/// its venue order id still fills.
#[rstest]
#[case::external_empty("", false)]
#[case::external_blank("   ", false)]
#[case::external_non_ascii("ordre-\u{e9}t\u{e9}", false)]
#[case::tracked_blank("   ", true)]
#[case::tracked_non_ascii("ordre-\u{e9}t\u{e9}", true)]
fn test_futures_fills_delta_treats_an_invalid_client_order_id_as_absent(
    #[case] cli_ord_id: &str,
    #[case] tracked: bool,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let venue_client_map = empty_string_map();

    if tracked {
        let cid = ClientOrderId::new("uuid-invalid-echo");
        state.register_identity(
            cid,
            make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
        );
        venue_client_map.insert("v-invalid-echo".to_string(), cid);
    }

    let fills = make_fills_delta(Some(cli_ord_id), "v-invalid-echo", "trade-invalid-echo");
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &venue_client_map,
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    if tracked {
        assert_eq!(events.len(), 2, "{events:?}");
        let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[1] else {
            panic!("expected OrderFilled, was {:?}", events[1]);
        };
        assert_eq!(
            filled.client_order_id,
            ClientOrderId::new("uuid-invalid-echo")
        );
    } else {
        assert_eq!(events.len(), 1, "{events:?}");
        let ExecutionEvent::Report(ExecutionReport::Fill(report)) = &events[0] else {
            panic!("expected a fill report, was {:?}", events[0]);
        };
        assert_eq!(report.client_order_id, None);
    }
}

#[rstest]
#[case::negative_remainder(dec!(-1), dec!(2))]
#[case::negative_fill(dec!(2), dec!(-1))]
#[case::overflow(Decimal::ONE, Decimal::MAX)]
fn test_futures_delta_drops_invalid_quantities_before_side_caches(
    #[case] qty: Decimal,
    #[case] filled: Decimal,
) {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    let cid = ClientOrderId::new("uuid-invalid-qty");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );
    let order_instrument_map = empty_instrument_id_map();
    let venue_client_map = empty_string_map();
    let venue_order_qty = empty_quantity_map();
    let delta = make_open_orders_delta(
        false,
        None,
        qty,
        filled,
        Some(cid.as_str()),
        "v-invalid-qty",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &order_instrument_map,
        &venue_client_map,
        &venue_order_qty,
        account_id(),
        UnixNanos::default(),
    );

    assert!(drain_events(&mut rx).is_empty());
    assert!(order_instrument_map.load().is_empty());
    assert!(venue_client_map.load().is_empty());
    assert!(venue_order_qty.load().is_empty());
}

#[rstest]
#[case::accepted(dec!(0.0001), Decimal::ZERO, "0.0001", "0.0000", OrderStatus::Accepted)]
#[case::partial_fill_rounded(
    dec!(0.00015),
    dec!(0.00015),
    "0.0003",
    "0.0002",
    OrderStatus::PartiallyFilled
)]
fn test_futures_delta_external_emits_status_report(
    #[case] qty: Decimal,
    #[case] filled: Decimal,
    #[case] expected_qty: Quantity,
    #[case] expected_filled: Quantity,
    #[case] expected_status: OrderStatus,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let venue_order_qty = empty_quantity_map();

    let delta = make_open_orders_delta(false, None, qty, filled, None, "v-ext-2");
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &venue_order_qty,
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = &events[0] else {
        panic!("expected an order status report, was {:?}", events[0]);
    };

    assert_eq!(report.venue_order_id, VenueOrderId::from("v-ext-2"));
    assert_eq!(report.order_status, expected_status);
    assert_eq!(report.quantity, expected_qty);
    assert_eq!(report.filled_qty, expected_filled);
    assert_eq!(venue_order_qty.load().get("v-ext-2"), Some(&expected_qty));
}

#[rstest]
fn test_futures_delta_modify_ack_emits_order_updated() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-modify-ack");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );
    let instruments = instruments_with(make_futures_perpetual());

    // Initial placement at 70_000.
    let placement = make_open_orders_delta(
        false,
        Some("new_placed_order_by_user"),
        dec!(0.0001),
        dec!(0.0),
        Some("uuid-modify-ack"),
        "v-modify",
    );
    dispatch::futures::open_orders_delta(
        &placement,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    let _ = drain_events(&mut rx);

    // Follow-up delta with the limit price moved to 71_000 (genuine modify).
    let mut amended = make_open_orders_delta(
        false,
        None,
        dec!(0.0001),
        dec!(0.0),
        Some("uuid-modify-ack"),
        "v-modify",
    );
    amended.order.limit_price = Some(dec!(71000));

    dispatch::futures::open_orders_delta(
        &amended,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Updated(_))
    ));
}

/// A tracked stop's open-orders delta with a new `stop_price` acknowledges a trigger edit: it
/// emits `OrderUpdated` with that trigger and no limit price.
#[rstest]
fn test_futures_delta_stop_price_change_emits_updated_trigger() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-modify-stop");
    state.register_identity(
        cid,
        make_identity(
            FUTURES_INSTRUMENT_ID,
            OrderSide::Sell,
            OrderType::StopMarket,
        ),
    );
    let instruments = instruments_with(make_futures_perpetual());
    let stop_delta = |stop_price| {
        let mut delta = make_open_orders_delta(
            false,
            None,
            dec!(0.0001),
            dec!(0.0),
            Some("uuid-modify-stop"),
            "v-modify-stop",
        );
        delta.order.order_type = KrakenFuturesOrderType::Stop;
        delta.order.limit_price = None;
        delta.order.stop_price = Some(stop_price);
        delta
    };

    for delta in [stop_delta(dec!(48000)), stop_delta(dec!(48500))] {
        dispatch::futures::open_orders_delta(
            &delta,
            &state,
            &emitter,
            &instruments,
            &empty_string_map(),
            &empty_instrument_id_map(),
            &empty_string_map(),
            &empty_quantity_map(),
            account_id(),
            UnixNanos::default(),
        );
    }

    let updated: Vec<_> = drain_events(&mut rx)
        .into_iter()
        .filter_map(|event| match event {
            ExecutionEvent::Order(OrderEventAny::Updated(updated)) => Some(updated),
            _ => None,
        })
        .collect();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].trigger_price, Some(Price::from("48500.0")));
    assert_eq!(updated[0].price, None);
}

#[rstest]
fn test_futures_delta_no_op_repeat_does_not_emit_updated() {
    // Two identical deltas - nothing changed - must not emit OrderUpdated.
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-noop");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );
    let instruments = instruments_with(make_futures_perpetual());

    let placement = make_open_orders_delta(
        false,
        Some("new_placed_order_by_user"),
        dec!(0.0001),
        dec!(0.0),
        Some("uuid-noop"),
        "v-noop",
    );
    dispatch::futures::open_orders_delta(
        &placement,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    let _ = drain_events(&mut rx);

    // Identical second delta.
    dispatch::futures::open_orders_delta(
        &placement,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert!(
        events.is_empty(),
        "no-op delta should not emit; saw {events:?}"
    );
}

#[rstest]
fn test_futures_delta_partial_fill_does_not_emit_updated() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-partial-fill");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );
    let instruments = instruments_with(make_futures_perpetual());

    // Placement.
    let placement = make_open_orders_delta(
        false,
        None,
        dec!(0.0002),
        dec!(0.0),
        Some("uuid-partial-fill"),
        "v-partial",
    );
    dispatch::futures::open_orders_delta(
        &placement,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    let _ = drain_events(&mut rx);

    // Follow-up delta announcing a partial fill (filled > previous).
    // Kraken Futures reports open remainder in qty (0.0001) and cumulative filled (0.0001).
    let partial = make_open_orders_delta(
        false,
        None,
        dec!(0.0001),
        dec!(0.0001),
        Some("uuid-partial-fill"),
        "v-partial",
    );
    dispatch::futures::open_orders_delta(
        &partial,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert!(
        events.is_empty(),
        "partial-fill delta should not emit OrderUpdated; saw {events:?}",
    );
}

#[rstest]
fn test_futures_fills_delta_terminal_cleanup_on_full_fill() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-terminal");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );
    let instruments = instruments_with(make_futures_perpetual());

    let fills = make_fills_delta(Some("uuid-terminal"), "v-term", "trade-term");
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );
    let _ = drain_events(&mut rx);

    // After full fill: identity removed, filled_orders set.
    assert!(state.lookup_identity(&cid).is_none());
    assert!(state.filled_orders.contains(&cid));
    assert!(state.previous_filled_qty(&cid).is_none());
}

#[rstest]
#[case::absent("0.0001", None, None, true)]
#[case::zero("0.0001", Some(Decimal::ZERO), None, true)]
#[case::below_size_precision("0.0001", Some(dec!(0.00001)), None, true)]
#[case::negative("0.0001", Some(dec!(-0.0001)), None, true)]
#[case::open("0.0001", Some(dec!(0.0001)), Some("0.0002"), false)]
#[case::open_below_tracked_size("0.0002", Some(dec!(0.0003)), None, false)]
#[case::zero_below_tracked_size("0.0002", Some(Decimal::ZERO), None, false)]
fn test_futures_fill_closes_at_the_tracked_size_unless_the_venue_reports_quantity_open(
    #[case] tracked_quantity: &str,
    #[case] remaining: Option<Decimal>,
    #[case] raised_quantity: Option<&str>,
    #[case] closes: bool,
) {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = register_tracked_identity(&state, "uuid-remaining", tracked_quantity);
    let mut fills = make_fills_delta(Some("uuid-remaining"), "v-remaining", "trade-remaining");
    fills.fills[0].remaining_order_qty = remaining;

    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);

    let mut expected = vec![(OrderEventType::Accepted, None)];

    if let Some(quantity) = raised_quantity {
        expected.push((OrderEventType::Updated, Some(Quantity::from(quantity))));
    }
    expected.push((OrderEventType::Filled, Some(Quantity::from("0.0001"))));

    assert_eq!(drain_order_quantities(&mut rx), expected);
    assert_eq!(state.filled_orders.contains(&cid), closes);
    assert_eq!(state.lookup_identity(&cid).is_none(), closes);
}

#[rstest]
fn test_futures_fills_past_a_stale_tracked_size_close_the_order_when_none_remains() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = register_tracked_identity(&state, "uuid-upsized", "0.0002");
    let mut first = make_fills_delta_with_qty(
        Some("uuid-upsized"),
        "v-upsized",
        "trade-upsized-1",
        dec!(0.0002),
    );
    first.fills[0].remaining_order_qty = Some(dec!(0.0001));
    let mut last = make_fills_delta_with_qty(
        Some("uuid-upsized"),
        "v-upsized",
        "trade-upsized-2",
        dec!(0.0001),
    );
    last.fills[0].remaining_order_qty = Some(Decimal::ZERO);

    dispatch_fills(&first, &state, &emitter, &instruments, &venue_client_map);

    assert!(state.lookup_identity(&cid).is_some());
    assert!(!state.filled_orders.contains(&cid));

    dispatch_fills(&last, &state, &emitter, &instruments, &venue_client_map);

    assert_eq!(
        drain_order_quantities(&mut rx),
        [
            (OrderEventType::Accepted, None),
            (OrderEventType::Updated, Some(Quantity::from("0.0003"))),
            (OrderEventType::Filled, Some(Quantity::from("0.0002"))),
            (OrderEventType::Filled, Some(Quantity::from("0.0001"))),
        ],
    );
    assert!(state.filled_orders.contains(&cid));
    assert!(state.lookup_identity(&cid).is_none());
}

#[rstest]
#[case::venue_open(Some(dec!(0.0002)), Some(dec!(0.0001)))]
#[case::venue_zero(Some(Decimal::ZERO), Some(Decimal::ZERO))]
#[case::absent(None, None)]
fn test_futures_cancel_deferred_past_a_stale_tracked_size_waits_for_every_fill(
    #[case] first_remaining: Option<Decimal>,
    #[case] last_remaining: Option<Decimal>,
) {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = register_tracked_identity(&state, "uuid-upsized-cancel", "0.0001");
    let removal = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0001),
        dec!(0.0002),
        Some("uuid-upsized-cancel"),
        "v-upsized-cancel",
    );
    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);

    assert_eq!(
        drain_order_quantities(&mut rx),
        [
            (OrderEventType::Accepted, None),
            (OrderEventType::Updated, Some(Quantity::from("0.0003"))),
        ],
    );

    for (trade_id, remaining) in [
        ("trade-upsized-cancel-1", first_remaining),
        ("trade-upsized-cancel-2", last_remaining),
    ] {
        let mut fills = make_fills_delta(Some("uuid-upsized-cancel"), "v-upsized-cancel", trade_id);
        fills.fills[0].remaining_order_qty = remaining;
        dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
    }

    assert_eq!(
        drain_order_quantities(&mut rx),
        [
            (OrderEventType::Filled, Some(Quantity::from("0.0001"))),
            (OrderEventType::Filled, Some(Quantity::from("0.0001"))),
            (OrderEventType::Canceled, None),
        ],
    );
    assert!(!state.filled_orders.contains(&cid));
    assert!(state.lookup_identity(&cid).is_none());
    assert!(state.pending_removal(&cid).is_none());
}

#[rstest]
fn test_futures_delta_stale_after_terminal_is_skipped() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-stale");
    // Pretend the order was filled and cleaned up earlier.
    state.insert_filled(cid);

    let delta = make_open_orders_delta(
        false,
        Some("status_update"),
        dec!(0.0001),
        dec!(0.0001),
        Some("uuid-stale"),
        "v-stale",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    assert!(drain_events(&mut rx).is_empty());
}

#[rstest]
fn test_futures_partial_fill_does_not_double_count_via_delta_and_fill() {
    // A 0.5/1.0 partial fill that arrives as both an OpenOrdersDelta
    // (filled=0.5) and a FillsDelta (last_qty=0.5) must result in cumulative
    // 0.5, not 1.0. Otherwise the order would be marked terminal early and
    // remaining fills would be stale-suppressed.
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-no-double");
    state.register_identity(
        cid,
        OrderIdentity {
            strategy_id: StrategyId::from("EXEC_TESTER-001"),
            instrument_id: InstrumentId::from(FUTURES_INSTRUMENT_ID),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from("0.001"),
        },
    );
    let instruments = instruments_with(make_futures_perpetual());

    // Placement delta - filled=0
    let placement = make_open_orders_delta(
        false,
        Some("new_placed_order_by_user"),
        dec!(0.001),
        dec!(0.0),
        Some("uuid-no-double"),
        "v-no-double",
    );
    dispatch::futures::open_orders_delta(
        &placement,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    // Partial-fill delta: open remainder qty=0.0005, filled=0.0005
    let partial = make_open_orders_delta(
        false,
        None,
        dec!(0.0005),
        dec!(0.0005),
        Some("uuid-no-double"),
        "v-no-double",
    );
    dispatch::futures::open_orders_delta(
        &partial,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    // Matching FillsDelta - last_qty=0.0005 (the same fill)
    let fill = KrakenFuturesFillsDelta {
        feed: KrakenFuturesFeed::Fills,
        username: None,
        fills: vec![KrakenFuturesFill {
            instrument: Some(Ustr::from(FUTURES_PRODUCT)),
            time: 0,
            price: dec!(70000),
            qty: dec!(0.0005),
            remaining_order_qty: None,
            order_id: "v-no-double".to_string(),
            cli_ord_id: Some("uuid-no-double".to_string()),
            fill_id: "trade-half".to_string(),
            fill_type: KrakenFillType::Maker,
            buy: true,
            fee_paid: Some(Decimal::ZERO),
            fee_currency: Some("USD".to_string()),
        }],
    };
    dispatch::futures::fills_delta(
        &fill,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    // Drain placement Accepted (1) + the fill OrderFilled (1) - no spurious OrderUpdated.
    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));

    // Identity must still exist with full original size (order is half-filled, not terminal).
    assert_eq!(
        state
            .lookup_identity(&cid)
            .expect("identity should not be cleaned up after a half fill")
            .quantity,
        Quantity::from("0.001"),
    );
    assert!(
        !state.filled_orders.contains(&cid),
        "filled_orders should not contain a partially-filled order",
    );

    // The fill side recorded cumulative = 0.0005 (not 0.0010).
    let cumulative = state.previous_filled_qty(&cid).expect("cumulative tracked");
    assert_eq!(cumulative, Quantity::from("0.0005"));

    // Final fill for the remaining 0.0005 must complete the order rather than
    // being rejected or stale-suppressed.
    let final_fill = make_fills_delta_with_qty(
        Some("uuid-no-double"),
        "v-no-double",
        "trade-final",
        dec!(0.0005),
    );
    dispatch::futures::fills_delta(
        &final_fill,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));
    assert!(state.lookup_identity(&cid).is_none());
    assert!(state.filled_orders.contains(&cid));
}

#[rstest]
fn test_futures_modify_ack_refreshes_tracked_quantity() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-modify-qty");
    state.register_identity(
        cid,
        OrderIdentity {
            strategy_id: StrategyId::from("EXEC_TESTER-001"),
            instrument_id: InstrumentId::from(FUTURES_INSTRUMENT_ID),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from("0.001"),
        },
    );
    let instruments = instruments_with(make_futures_perpetual());

    // Placement at qty=0.001
    let placement = make_open_orders_delta(
        false,
        None,
        dec!(0.001),
        dec!(0.0),
        Some("uuid-modify-qty"),
        "v-modify-qty",
    );
    dispatch::futures::open_orders_delta(
        &placement,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    let _ = drain_events(&mut rx);

    // Modify ack: qty grew to 0.002
    let modify = make_open_orders_delta(
        false,
        None,
        dec!(0.002),
        dec!(0.0),
        Some("uuid-modify-qty"),
        "v-modify-qty",
    );
    dispatch::futures::open_orders_delta(
        &modify,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    let _ = drain_events(&mut rx);

    // Identity now reflects the new size.
    let updated_identity = state.lookup_identity(&cid).expect("identity present");
    assert_eq!(updated_identity.quantity, Quantity::from("0.002"));
}

#[rstest]
fn test_futures_amend_quantity_on_partially_filled_order_updates_tracked_size() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-amend-part");
    state.register_identity(
        cid,
        OrderIdentity {
            strategy_id: StrategyId::from("EXEC_TESTER-001"),
            instrument_id: InstrumentId::from(FUTURES_INSTRUMENT_ID),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from("0.002"),
        },
    );
    let instruments = instruments_with(make_futures_perpetual());

    // 1. Placement delta: qty=0.002, filled=0
    let placement = make_open_orders_delta(
        false,
        None,
        dec!(0.002),
        dec!(0.0),
        Some("uuid-amend-part"),
        "v-amend-part",
    );
    dispatch::futures::open_orders_delta(
        &placement,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    let _ = drain_events(&mut rx);

    // 2. Partial fill: remainder qty=0.001, filled=0.001 (total size unchanged: 0.002)
    let partial = make_open_orders_delta(
        false,
        None,
        dec!(0.001),
        dec!(0.001),
        Some("uuid-amend-part"),
        "v-amend-part",
    );
    dispatch::futures::open_orders_delta(
        &partial,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    let events = drain_events(&mut rx);
    assert!(
        events.is_empty(),
        "partial fill should not emit OrderUpdated; saw {events:?}",
    );
    assert_eq!(
        state.lookup_identity(&cid).unwrap().quantity,
        Quantity::from("0.002"),
    );

    // 3. User amends remaining size from 0.001 to 0.0015 (new total size: 0.0015 + 0.001 = 0.0025)
    let amend = make_open_orders_delta(
        false,
        None,
        dec!(0.0015),
        dec!(0.001),
        Some("uuid-amend-part"),
        "v-amend-part",
    );
    dispatch::futures::open_orders_delta(
        &amend,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1, "expected OrderUpdated, saw {events:?}");
    let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = &events[0] else {
        panic!("expected OrderUpdated, was {:?}", events[0]);
    };
    assert_eq!(updated.quantity, Quantity::from("0.0025"));

    // Tracked identity quantity must be updated to 0.0025
    assert_eq!(
        state.lookup_identity(&cid).unwrap().quantity,
        Quantity::from("0.0025"),
    );
}

#[rstest]
fn test_cleanup_terminal_clears_all_dispatch_state() {
    // Cleanup is what the rejection paths in submit_single_order /
    // submit_order_list call when a REST submit fails - the order will
    // never appear on the wire so the dispatch entry must not leak.
    let state = WsDispatchState::new();
    let cid = ClientOrderId::new("uuid-rejected");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );
    state.insert_accepted(cid);
    state.record_filled_qty(cid, Quantity::from("0.0001"));

    state.cleanup_terminal(&cid);

    assert!(state.lookup_identity(&cid).is_none());
    assert!(!state.emitted_accepted.contains(&cid));
    assert!(state.previous_filled_qty(&cid).is_none());
}

#[rstest]
fn test_truncated_id_map_resolves_full_client_order_id() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let full_cid = ClientOrderId::new("full-uuid-aaaaaaaaaaaaaaaaaaaa");
    state.register_identity(
        full_cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );
    let truncated_id_map = empty_string_map();
    truncated_id_map.insert("trunc-aaa".to_string(), full_cid);

    // The wire message carries the truncated id; dispatch must resolve it
    // to the full id and find the registered identity.
    let delta = make_open_orders_delta(
        false,
        None,
        dec!(0.0001),
        Decimal::ZERO,
        Some("trunc-aaa"),
        "v-trunc",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &truncated_id_map,
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = &events[0] else {
        panic!("expected OrderAccepted, was {:?}", events[0]);
    };
    assert_eq!(accepted.client_order_id, full_cid);
}

#[rstest]
fn test_futures_held_order_cancel_without_fills_emits_canceled_with_reason() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-mp-unfilled");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );

    let delta = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0001),
        dec!(0.0),
        Some("uuid-mp-unfilled"),
        "v-mp-unfilled",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));

    let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = &events[1] else {
        panic!("expected OrderCanceled, was {:?}", events[1]);
    };

    assert_eq!(canceled.reason, Some(Ustr::from("cancelled_by_user")));
    assert!(state.lookup_identity(&cid).is_none());
}

#[rstest]
fn test_futures_held_order_full_fill_before_cancel_response_converges() {
    // A held order can fill before its cancel answers notFound
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-mp-filled");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );
    let instruments = instruments_with(make_futures_perpetual());

    let fills = make_fills_delta(Some("uuid-mp-filled"), "v-mp-filled", "trade-mp-filled");
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let removal = make_open_orders_delta(
        true,
        Some("full_fill"),
        dec!(0.0),
        dec!(0.0001),
        Some("uuid-mp-filled"),
        "v-mp-filled",
    );
    dispatch::futures::open_orders_delta(
        &removal,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(
        events.len(),
        2,
        "expected Accepted + Filled, was {events:?}"
    );
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));
    assert!(state.filled_orders.contains(&cid));
    assert!(state.lookup_identity(&cid).is_none());
}

#[rstest]
fn test_futures_held_amend_full_fill_leaves_nothing_to_cancel() {
    // A held amend trades before cancellation can remove its remainder
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-mp-amend");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );
    let instruments = instruments_with(make_futures_perpetual());

    let placement = make_open_orders_delta(
        false,
        Some("new_placed_order_by_user"),
        dec!(0.0001),
        dec!(0.0),
        Some("uuid-mp-amend"),
        "v-mp-amend",
    );
    dispatch::futures::open_orders_delta(
        &placement,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    let _ = drain_events(&mut rx);

    // The released amendment reprices the order to cross the book.
    let mut reprice = make_open_orders_delta(
        false,
        None,
        dec!(0.0001),
        dec!(0.0),
        Some("uuid-mp-amend"),
        "v-mp-amend",
    );
    reprice.order.limit_price = Some(dec!(70100));
    dispatch::futures::open_orders_delta(
        &reprice,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let fills = make_fills_delta(Some("uuid-mp-amend"), "v-mp-amend", "trade-mp-amend");
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 2, "expected Updated + Filled, was {events:?}");

    let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = &events[0] else {
        panic!("expected OrderUpdated, was {:?}", events[0]);
    };

    assert_eq!(updated.price, Some(Price::from("70100.0")));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));
}

#[rstest]
#[case::fills_first(true)]
#[case::orders_first(false)]
fn test_futures_split_amend_reduction_then_reprice(#[case] fills_first: bool) {
    let frames: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("../../test_data/ws_futures_split_amend.json")).unwrap();
    let placement: KrakenFuturesOpenOrdersDelta =
        serde_json::from_value(frames[0].clone()).unwrap();
    let cid = ClientOrderId::from(placement.order.cli_ord_id.as_deref().unwrap());
    let venue_order_id = VenueOrderId::from(placement.order.order_id.as_str());
    let instrument_id = InstrumentId::from("PF_APEUSD.KRAKEN");
    let strategy_id = StrategyId::from("EXEC_TESTER-001");
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    state.register_identity(
        cid,
        OrderIdentity {
            strategy_id,
            instrument_id,
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from("0.0040"),
        },
    );

    let instrument = CryptoPerpetual::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::from("PF_APEUSD"))
        .base_currency(Currency::get_or_create_crypto("APE"))
        .quote_currency(Currency::USD())
        .settlement_currency(Currency::USD())
        .is_inverse(false)
        .price_precision(1)
        .size_precision(4)
        .price_increment(Price::from("0.5"))
        .size_increment(Quantity::from("0.0001"))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    let instruments = instruments_with(InstrumentAny::CryptoPerpetual(instrument));
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(emitter.trader_id())
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(cid)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.0040"))
        .price(Price::from("70000.0"))
        .submit(true)
        .build();

    let resting = (
        "0.0040",
        "70000.0",
        "0.0000",
        "0.0040",
        OrderStatus::Accepted,
    );
    let reduced = (
        "0.0025",
        "70000.0",
        "0.0000",
        "0.0025",
        OrderStatus::Accepted,
    );
    let partial = (
        "0.0025",
        "70000.0",
        "0.0007",
        "0.0018",
        OrderStatus::PartiallyFilled,
    );
    let repriced = (
        "0.0025",
        "70123.5",
        "0.0007",
        "0.0018",
        OrderStatus::PartiallyFilled,
    );

    let sequence = if fills_first {
        [
            (0, resting),
            (1, reduced),
            (2, partial),
            (3, partial),
            (4, repriced),
        ]
    } else {
        [
            (0, resting),
            (1, reduced),
            (3, reduced),
            (2, partial),
            (4, repriced),
        ]
    };

    let mut accepted = 0;
    let mut updated = 0;
    let mut filled = 0;

    for (index, (quantity, price, expected_filled, leaves, status)) in sequence {
        if index == 1 {
            let pending = OrderPendingUpdateSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(cid)
                .account_id(account_id())
                .venue_order_id(venue_order_id)
                .build();
            order.apply(OrderEventAny::PendingUpdate(pending)).unwrap();
            assert_eq!(order.status(), OrderStatus::PendingUpdate);
        }

        if index == 2 {
            let delta: KrakenFuturesFillsDelta =
                serde_json::from_value(frames[index].clone()).unwrap();
            dispatch::futures::fills_delta(
                &delta,
                &state,
                &emitter,
                &instruments,
                &empty_string_map(),
                &empty_string_map(),
                account_id(),
                UnixNanos::default(),
            );
        } else {
            let delta: KrakenFuturesOpenOrdersDelta =
                serde_json::from_value(frames[index].clone()).unwrap();
            dispatch::futures::open_orders_delta(
                &delta,
                &state,
                &emitter,
                &instruments,
                &empty_string_map(),
                &empty_instrument_id_map(),
                &empty_string_map(),
                &empty_quantity_map(),
                account_id(),
                UnixNanos::default(),
            );
        }

        let events = drain_events(&mut rx);
        assert_eq!(
            events.len(),
            usize::from(index != 3),
            "frame {index}: {events:?}"
        );

        for event in events {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected tracked order event, was {event:?}");
            };

            assert_eq!(event.trader_id(), order.trader_id());
            assert_eq!(event.strategy_id(), strategy_id);
            assert_eq!(event.instrument_id(), instrument_id);
            assert_eq!(event.client_order_id(), cid);
            assert_eq!(event.venue_order_id(), Some(venue_order_id));
            assert_eq!(event.account_id(), Some(account_id()));

            match (index, &event) {
                (0, OrderEventAny::Accepted(_)) => accepted += 1,
                (1 | 4, OrderEventAny::Updated(event)) => {
                    updated += 1;
                    assert_eq!(event.quantity, Quantity::from("0.0025"));

                    assert_eq!(event.price, Some(Price::from(price)));
                    assert_eq!(event.trigger_price, None);
                    assert!(!event.reconciliation);
                }
                (2, OrderEventAny::Filled(event)) => {
                    filled += 1;
                    assert_eq!(
                        event.trade_id,
                        TradeId::from("f4651c55-bba6-477d-a013-8a07b2fd85d1")
                    );
                    assert_eq!(event.order_side, OrderSide::Buy);
                    assert_eq!(event.order_type, OrderType::Limit);
                    assert_eq!(event.last_qty, Quantity::from("0.0007"));
                    assert_eq!(event.last_px, Price::from("70000.0"));
                    assert_eq!(event.currency, Currency::USD());
                    assert_eq!(event.liquidity_side, LiquiditySide::Maker);
                    assert_eq!(event.commission, Some(Money::from("0.02 USD")));
                }
                _ => panic!("unexpected event for frame {index}: {event:?}"),
            }

            order.apply(event).unwrap();
        }

        assert_eq!(order.status(), status, "frame {index}");
        assert_eq!(order.quantity(), Quantity::from(quantity));
        assert_eq!(order.price(), Some(Price::from(price)));
        assert_eq!(order.filled_qty(), Quantity::from(expected_filled));
        assert_eq!(order.leaves_qty(), Quantity::from(leaves));
        assert_eq!(order.client_order_id(), cid);
        assert_eq!(order.venue_order_id(), Some(venue_order_id));
        assert_eq!(order.account_id(), Some(account_id()));
        assert!(order.is_open());
        assert!(!order.is_closed());
        let identity = state
            .lookup_identity(&cid)
            .expect("resting identity retained");
        assert_eq!(identity.quantity, order.quantity());
        assert_eq!(identity.strategy_id, strategy_id);
        assert_eq!(identity.instrument_id, instrument_id);
        assert_eq!(identity.order_side, OrderSide::Buy);
        assert_eq!(identity.order_type, OrderType::Limit);
        assert!(!state.filled_orders.contains(&cid));
    }

    assert_eq!((accepted, updated, filled), (1, 2, 1));
    assert_eq!(order.event_count(), 7);
    assert_eq!(order.avg_px(), Some(dec!(70000)));
    assert_eq!(
        state.previous_filled_qty(&cid),
        Some(Quantity::from("0.0007"))
    );
}

#[rstest]
fn test_futures_self_trade_on_release_cancels_resting_maker() {
    // Maker Protection: a released aggressor cancels the account's own
    // resting maker regardless of the configured self-trade strategy. The
    // maker's cancel delta must converge with the venue reason preserved.
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-mp-maker");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Sell, OrderType::Limit),
    );

    let delta = make_open_orders_delta(
        true,
        Some("CANCELLED_BY_SELF_TRADE"),
        dec!(0.0001),
        dec!(0.0),
        Some("uuid-mp-maker"),
        "v-mp-maker",
    );
    dispatch::futures::open_orders_delta(
        &delta,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));

    let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = &events[1] else {
        panic!("expected OrderCanceled, was {:?}", events[1]);
    };

    assert_eq!(canceled.reason, Some(Ustr::from("CANCELLED_BY_SELF_TRADE")));
    assert!(state.lookup_identity(&cid).is_none());
}

#[rstest]
fn test_futures_late_fill_after_terminal_cancel_falls_back_to_report() {
    // Cross-feed race safety net: a terminal cancel delta that overtakes the
    // fill it belongs with must not strand the fill. Once the identity is
    // cleaned up the late fill degrades to an external FillReport instead of
    // being dropped silently.
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-mp-late-fill");
    state.register_identity(
        cid,
        make_identity(FUTURES_INSTRUMENT_ID, OrderSide::Buy, OrderType::Limit),
    );
    let instruments = instruments_with(make_futures_perpetual());

    let cancel = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0001),
        dec!(0.0),
        Some("uuid-mp-late-fill"),
        "v-mp-late-fill",
    );
    dispatch::futures::open_orders_delta(
        &cancel,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let fills = make_fills_delta(Some("uuid-mp-late-fill"), "v-mp-late-fill", "trade-mp-late");
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(
        events.len(),
        3,
        "expected Accepted + Canceled + FillReport, was {events:?}"
    );
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Canceled(_))
    ));
    assert!(
        matches!(events[2], ExecutionEvent::Report(_)),
        "late fill must degrade to a FillReport, was {:?}",
        events[2]
    );
}

fn register_tracked_identity(
    state: &WsDispatchState,
    client_order_id: &str,
    quantity: &str,
) -> ClientOrderId {
    let cid = ClientOrderId::new(client_order_id);
    state.register_identity(
        cid,
        OrderIdentity {
            strategy_id: StrategyId::from("EXEC_TESTER-001"),
            instrument_id: InstrumentId::from(FUTURES_INSTRUMENT_ID),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from(quantity),
        },
    );

    cid
}

#[rstest]
#[case("partial_fill")]
#[case("cancelled_by_user")]
#[case("dead_man_switch")]
fn test_futures_cancel_after_fills_emits_canceled(#[case] reason: &str) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = register_tracked_identity(&state, "uuid-mp-part-fill-first", "0.001");
    let instruments = instruments_with(make_futures_perpetual());

    let fills = make_fills_delta_with_qty(
        Some("uuid-mp-part-fill-first"),
        "v-mp-part-fill-first",
        "trade-mp-part-1",
        dec!(0.0004),
    );
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let removal = make_open_orders_delta(
        true,
        Some(reason),
        dec!(0.001),
        dec!(0.0004),
        Some("uuid-mp-part-fill-first"),
        "v-mp-part-fill-first",
    );
    dispatch::futures::open_orders_delta(
        &removal,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(
        events.len(),
        3,
        "expected Accepted + Filled + Canceled, was {events:?}"
    );
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));

    let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = &events[2] else {
        panic!("expected OrderCanceled, was {:?}", events[2]);
    };

    assert_eq!(canceled.reason, Some(Ustr::from(reason)));
    assert!(state.lookup_identity(&cid).is_none());
    assert!(state.pending_removal(&cid).is_none());
}

#[rstest]
#[case("partial_fill")]
#[case("cancelled_by_user")]
#[case("dead_man_switch")]
fn test_futures_cancel_before_fills_defers_cancel_until_fill(#[case] reason: &str) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = register_tracked_identity(&state, "uuid-mp-part-removal-first", "0.001");
    let instruments = instruments_with(make_futures_perpetual());

    let removal = make_open_orders_delta(
        true,
        Some(reason),
        dec!(0.001),
        dec!(0.0004),
        Some("uuid-mp-part-removal-first"),
        "v-mp-part-removal-first",
    );
    dispatch::futures::open_orders_delta(
        &removal,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    assert!(
        drain_events(&mut rx).is_empty(),
        "deferred removal must not emit before its fill"
    );
    let pending = state.pending_removal(&cid).expect("removal parked");
    assert_eq!(pending.venue_filled, Quantity::from("0.0004"));
    assert_eq!(pending.reason.as_deref(), Some(reason));

    let fills = make_fills_delta_with_qty(
        Some("uuid-mp-part-removal-first"),
        "v-mp-part-removal-first",
        "trade-mp-part-2",
        dec!(0.0004),
    );
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(
        events.len(),
        3,
        "expected Accepted + Filled + Canceled, was {events:?}"
    );
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));
    assert!(matches!(
        events[2],
        ExecutionEvent::Order(OrderEventAny::Canceled(_))
    ));
    assert!(state.lookup_identity(&cid).is_none());
    assert!(state.pending_removal(&cid).is_none());
}

#[rstest]
#[case("partial_fill")]
#[case("cancelled_by_user")]
#[case("dead_man_switch")]
fn test_futures_cancel_deferred_across_multiple_fills(#[case] reason: &str) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = register_tracked_identity(&state, "uuid-mp-part-multi", "0.001");
    let instruments = instruments_with(make_futures_perpetual());

    let removal = make_open_orders_delta(
        true,
        Some(reason),
        dec!(0.001),
        dec!(0.0006),
        Some("uuid-mp-part-multi"),
        "v-mp-part-multi",
    );
    dispatch::futures::open_orders_delta(
        &removal,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    let _ = drain_events(&mut rx);

    let first_fill = make_fills_delta_with_qty(
        Some("uuid-mp-part-multi"),
        "v-mp-part-multi",
        "trade-mp-multi-1",
        dec!(0.0002),
    );
    dispatch::futures::fills_delta(
        &first_fill,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(
        events.len(),
        2,
        "first fill must not close the order, was {events:?}"
    );
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));
    assert!(state.lookup_identity(&cid).is_some());

    let second_fill = make_fills_delta_with_qty(
        Some("uuid-mp-part-multi"),
        "v-mp-part-multi",
        "trade-mp-multi-2",
        dec!(0.0004),
    );
    dispatch::futures::fills_delta(
        &second_fill,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(
        events.len(),
        2,
        "expected Filled + Canceled, was {events:?}"
    );
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Canceled(_))
    ));
    assert!(state.lookup_identity(&cid).is_none());
}

#[rstest]
#[case("partial_fill")]
#[case("cancelled_by_user")]
#[case("dead_man_switch")]
fn test_futures_pending_removal_superseded_by_full_fill(#[case] reason: &str) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = register_tracked_identity(&state, "uuid-mp-part-full", "0.0001");
    let instruments = instruments_with(make_futures_perpetual());

    let removal = make_open_orders_delta(
        true,
        Some(reason),
        dec!(0.0001),
        dec!(0.0001),
        Some("uuid-mp-part-full"),
        "v-mp-part-full",
    );
    dispatch::futures::open_orders_delta(
        &removal,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
    assert!(drain_events(&mut rx).is_empty());
    assert!(state.pending_removal(&cid).is_some());

    let fills = make_fills_delta(Some("uuid-mp-part-full"), "v-mp-part-full", "trade-mp-full");
    dispatch::futures::fills_delta(
        &fills,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &empty_string_map(),
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(
        events.len(),
        2,
        "expected Accepted + Filled with no trailing Canceled, was {events:?}"
    );
    assert!(matches!(
        events[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        events[1],
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));
    assert!(state.filled_orders.contains(&cid));
    assert!(state.pending_removal(&cid).is_none());
}

#[rstest]
fn test_futures_partial_removal_untracked_is_skipped() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());

    let removal = make_open_orders_delta(
        true,
        Some("partial_fill"),
        dec!(0.001),
        dec!(0.0004),
        Some("uuid-untracked-part"),
        "v-untracked-part",
    );
    dispatch::futures::open_orders_delta(
        &removal,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    assert!(drain_events(&mut rx).is_empty());
}

#[rstest]
fn test_futures_partial_removal_without_client_id_is_skipped() {
    // External report path would emit a terminal event and orphan the fill
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());

    let removal = make_open_orders_delta(
        true,
        Some("partial_fill"),
        dec!(0.001),
        dec!(0.0004),
        None,
        "v-no-cli-id",
    );
    dispatch::futures::open_orders_delta(
        &removal,
        &state,
        &emitter,
        &instruments_with(make_futures_perpetual()),
        &empty_string_map(),
        &empty_instrument_id_map(),
        &empty_string_map(),
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );

    assert!(
        drain_events(&mut rx).is_empty(),
        "unresolved partial-fill removal must not emit a terminal report"
    );
}

fn dispatch_delta(
    delta: &KrakenFuturesOpenOrdersDelta,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    venue_client_map: &Arc<AtomicMap<String, ClientOrderId>>,
) {
    dispatch::futures::open_orders_delta(
        delta,
        state,
        emitter,
        instruments,
        &empty_string_map(),
        &empty_instrument_id_map(),
        venue_client_map,
        &empty_quantity_map(),
        account_id(),
        UnixNanos::default(),
    );
}

fn dispatch_fills(
    fills: &KrakenFuturesFillsDelta,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    venue_client_map: &Arc<AtomicMap<String, ClientOrderId>>,
) {
    dispatch::futures::fills_delta(
        fills,
        state,
        emitter,
        instruments,
        &empty_string_map(),
        venue_client_map,
        account_id(),
        UnixNanos::default(),
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "test cases share dispatch inputs and vary order identity and quantity"
)]
fn place_linked_tracked_order(
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    venue_client_map: &Arc<AtomicMap<String, ClientOrderId>>,
    client_order_id: &str,
    venue_order_id: &str,
    quantity: Decimal,
) -> ClientOrderId {
    let cid = register_tracked_identity(state, client_order_id, &quantity.to_string());
    let placement = make_open_orders_delta(
        false,
        Some("new_placed_order_by_user"),
        quantity,
        Decimal::ZERO,
        Some(client_order_id),
        venue_order_id,
    );
    dispatch_delta(&placement, state, emitter, instruments, venue_client_map);

    let events = drain_events(rx);
    assert!(
        matches!(
            events.as_slice(),
            [ExecutionEvent::Order(OrderEventAny::Accepted(_))]
        ),
        "expected the placement Accepted, was {events:?}"
    );
    assert_eq!(venue_client_map.load().get(venue_order_id), Some(&cid));

    cid
}

#[rstest]
#[case::modify_ack(dec!(71000), Some(Price::from("71000.0")))]
#[case::no_op_repeat(dec!(70000), None)]
fn test_futures_update_without_a_valid_echo_applies_to_a_linked_tracked_order(
    #[case] limit_price: Decimal,
    #[case] expected_price: Option<Price>,
    #[values(None, Some(""), Some("   "), Some("ordre-\u{e9}t\u{e9}"))] echo: Option<&str>,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = place_linked_tracked_order(
        &state,
        &emitter,
        &mut rx,
        &instruments,
        &venue_client_map,
        "uuid-link-update",
        "v-link-update",
        dec!(0.001),
    );

    let mut update = make_open_orders_delta(
        false,
        None,
        dec!(0.001),
        Decimal::ZERO,
        echo,
        "v-link-update",
    );
    update.order.limit_price = Some(limit_price);
    dispatch_delta(&update, &state, &emitter, &instruments, &venue_client_map);

    let events = drain_events(&mut rx);

    match expected_price {
        Some(price) => {
            let [ExecutionEvent::Order(OrderEventAny::Updated(updated))] = events.as_slice() else {
                panic!("expected OrderUpdated, was {events:?}");
            };

            assert_eq!(updated.client_order_id, cid);
            assert_eq!(updated.price, Some(price));
        }
        None => assert!(events.is_empty(), "expected no events, was {events:?}"),
    }
}

#[rstest]
fn test_futures_partial_fill_update_without_a_valid_echo_fills_a_linked_tracked_order_once(
    #[values(None, Some(""), Some("   "), Some("ordre-\u{e9}t\u{e9}"))] echo: Option<&str>,
    #[values(true, false)] fills_first: bool,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = place_linked_tracked_order(
        &state,
        &emitter,
        &mut rx,
        &instruments,
        &venue_client_map,
        "uuid-link-partial",
        "v-link-partial",
        dec!(0.001),
    );

    let partial = make_open_orders_delta(
        false,
        Some("partial_fill"),
        dec!(0.0005),
        dec!(0.0005),
        echo,
        "v-link-partial",
    );
    let fills =
        make_fills_delta_with_qty(None, "v-link-partial", "trade-link-partial", dec!(0.0005));

    if fills_first {
        dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
        dispatch_delta(&partial, &state, &emitter, &instruments, &venue_client_map);
    } else {
        dispatch_delta(&partial, &state, &emitter, &instruments, &venue_client_map);
        dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
    }

    let events = drain_events(&mut rx);

    let [ExecutionEvent::Order(OrderEventAny::Filled(filled))] = events.as_slice() else {
        panic!("expected a single OrderFilled, was {events:?}");
    };

    assert_eq!(filled.client_order_id, cid);
    assert_eq!(filled.last_qty, Quantity::from("0.0005"));
    assert!(state.lookup_identity(&cid).is_some());
    assert!(!state.filled_orders.contains(&cid));
}

#[rstest]
fn test_futures_delta_without_an_echo_for_a_stale_link_skips_a_tracked_order_reusing_its_id(
    #[values(true, false)] tracked_placed: bool,
    #[values(false, true)] previously_tracked: bool,
    #[values(false, true)] is_cancel: bool,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let external = make_open_orders_delta(
        false,
        Some("new_placed_order_by_user"),
        dec!(0.001),
        Decimal::ZERO,
        Some("uuid-reused"),
        "v-external",
    );

    if previously_tracked {
        let cid = register_tracked_identity(&state, "uuid-reused", "0.001");
        dispatch_delta(&external, &state, &emitter, &instruments, &venue_client_map);
        assert!(matches!(
            drain_events(&mut rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::Accepted(_))]
        ));
        state.cleanup_terminal(&cid);
    } else {
        dispatch_delta(&external, &state, &emitter, &instruments, &venue_client_map);
        assert!(matches!(
            drain_events(&mut rx).as_slice(),
            [ExecutionEvent::Report(ExecutionReport::Order(_))]
        ));
    }

    let cid = if tracked_placed {
        place_linked_tracked_order(
            &state,
            &emitter,
            &mut rx,
            &instruments,
            &venue_client_map,
            "uuid-reused",
            "v-local",
            dec!(0.002),
        )
    } else {
        register_tracked_identity(&state, "uuid-reused", "0.002")
    };

    assert_eq!(venue_client_map.load().get("v-external"), Some(&cid));

    let delta = make_open_orders_delta(
        is_cancel,
        Some(if is_cancel {
            "cancelled_by_user"
        } else {
            "edited_by_user"
        }),
        dec!(0.0011),
        dec!(0.001),
        None,
        "v-external",
    );

    dispatch_delta(&delta, &state, &emitter, &instruments, &venue_client_map);
    let events = drain_events(&mut rx);

    let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
        panic!("expected an order status report, was {events:?}");
    };

    assert_eq!(report.client_order_id, None);
    assert_eq!(report.venue_order_id, VenueOrderId::from("v-external"));
    assert_eq!(
        state
            .lookup_identity(&cid)
            .map(|identity| identity.quantity),
        Some(Quantity::from("0.002")),
    );
    assert!(state.pending_removal(&cid).is_none());

    let mut fills = make_fills_delta_with_qty(
        Some("uuid-reused"),
        "v-local",
        "trade-reused-id",
        dec!(0.002),
    );
    fills.fills[0].remaining_order_qty = Some(Decimal::ZERO);
    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);

    assert_eq!(
        drain_order_quantities(&mut rx).last(),
        Some(&(OrderEventType::Filled, Some(Quantity::from("0.002")))),
    );
    assert!(state.filled_orders.contains(&cid));
}

#[rstest]
#[case::first_delta_already_filled(None, dec!(0.002), dec!(0.0005), "v-partial", "new_placed_order_by_user")]
#[case::first_delta_reduced(None, dec!(0.001), Decimal::ZERO, "v-reduced", "new_placed_order_by_user")]
#[case::first_delta_amended(None, dec!(0.002), Decimal::ZERO, "v-amended", "edited_by_user")]
#[case::conflicting_venue_id(Some("v-original"), dec!(0.002), Decimal::ZERO, "v-other", "new_placed_order_by_user")]
fn test_futures_no_echo_update_reconciles_without_a_confirmed_venue_link(
    #[case] original_venue_order_id: Option<&str>,
    #[case] qty: Decimal,
    #[case] filled: Decimal,
    #[case] venue_order_id: &str,
    #[case] reason: &str,
) {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let client_order_id = "uuid-unconfirmed-link";
    let submitted_qty = dec!(0.002);

    if let Some(original_venue_order_id) = original_venue_order_id {
        place_linked_tracked_order(
            &state,
            &emitter,
            &mut rx,
            &instruments,
            &venue_client_map,
            client_order_id,
            original_venue_order_id,
            submitted_qty,
        );
    } else {
        register_tracked_identity(&state, client_order_id, &submitted_qty.to_string());
    }

    let mut delta = make_open_orders_delta(
        false,
        Some(reason),
        qty - filled,
        filled,
        Some(client_order_id),
        venue_order_id,
    );
    delta.order.limit_price = Some(dec!(71000));
    dispatch_delta(&delta, &state, &emitter, &instruments, &venue_client_map);

    delta.order.cli_ord_id = None;
    drain_events(&mut rx);
    dispatch_delta(&delta, &state, &emitter, &instruments, &venue_client_map);

    let events = drain_events(&mut rx);

    let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
        panic!("expected an order status report, was {events:?}");
    };

    assert_eq!(report.client_order_id, None);
    assert_eq!(report.venue_order_id, VenueOrderId::new(venue_order_id));
    assert_eq!(report.quantity.as_decimal(), qty);
    assert_eq!(report.filled_qty.as_decimal(), filled);
    assert_eq!(report.price, Some(Price::from("71000.0")));
}

#[rstest]
#[case::missing_instrument("trade-dropped", None)]
#[case::unknown_instrument("trade-dropped", Some("PF_UNKNOWN"))]
#[case::invalid_trade_id("", Some(FUTURES_PRODUCT))]
fn test_futures_partial_fill_update_reconciles_after_a_dropped_fill(
    #[case] trade_id: &str,
    #[case] instrument: Option<&str>,
) {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let venue_order_id = "v-dropped-fill";
    place_linked_tracked_order(
        &state,
        &emitter,
        &mut rx,
        &instruments,
        &venue_client_map,
        "uuid-dropped-fill",
        venue_order_id,
        dec!(0.002),
    );

    let mut fills = make_fills_delta_with_qty(None, venue_order_id, trade_id, dec!(0.0005));
    fills.fills[0].instrument = instrument.map(Ustr::from);
    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);

    let partial = make_open_orders_delta(
        false,
        Some("partial_fill"),
        dec!(0.0015),
        dec!(0.0005),
        None,
        venue_order_id,
    );
    dispatch_delta(&partial, &state, &emitter, &instruments, &venue_client_map);

    let events = drain_events(&mut rx);

    let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
        panic!("expected an order status report, was {events:?}");
    };

    assert_eq!(report.client_order_id, None);
    assert_eq!(report.venue_order_id, VenueOrderId::new(venue_order_id));
    assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
    assert_eq!(report.quantity, Quantity::from("0.002"));
    assert_eq!(report.filled_qty, Quantity::from("0.0005"));
}

#[rstest]
#[case::ordinary("cancelled_by_user", true)]
#[case::partial_fill("partial_fill", false)]
fn test_futures_linked_removal_without_an_echo_retains_its_report_behavior(
    #[case] reason: &str,
    #[case] report_expected: bool,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = place_linked_tracked_order(
        &state,
        &emitter,
        &mut rx,
        &instruments,
        &venue_client_map,
        "uuid-linked-removal",
        "v-linked-removal",
        dec!(0.001),
    );
    let removal = make_open_orders_delta(
        true,
        Some(reason),
        dec!(0.0006),
        dec!(0.0004),
        None,
        "v-linked-removal",
    );

    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);

    let events = drain_events(&mut rx);
    if report_expected {
        let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
            panic!("expected the cancellation report, was {events:?}");
        };

        assert_eq!(report.client_order_id, None);
        assert_eq!(
            report.venue_order_id,
            VenueOrderId::from("v-linked-removal")
        );
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.filled_qty, Quantity::from("0.0004"));
    } else {
        assert!(events.is_empty(), "expected no events, was {events:?}");
    }

    assert!(state.pending_removal(&cid).is_none());
}

#[rstest]
#[case::size_reduction_with_fill_in_flight(dec!(0.0002), true)]
#[case::terminal_delta_before_fill(dec!(0.0001), false)]
fn test_futures_terminal_delta_without_an_echo_uses_reconciliation(
    #[case] order_qty: Decimal,
    #[case] fills_first: bool,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = place_linked_tracked_order(
        &state,
        &emitter,
        &mut rx,
        &instruments,
        &venue_client_map,
        "uuid-linked-reduction",
        "v-linked-reduction",
        order_qty,
    );

    if fills_first {
        let fills =
            make_fills_delta_with_qty(None, "v-linked-reduction", "trade-reduction", dec!(0.0001));
        dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
        assert!(matches!(
            drain_events(&mut rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::Filled(_))]
        ));
    }

    let reduction = make_open_orders_delta(
        false,
        Some("edited_by_user"),
        Decimal::ZERO,
        dec!(0.0001),
        None,
        "v-linked-reduction",
    );
    dispatch_delta(
        &reduction,
        &state,
        &emitter,
        &instruments,
        &venue_client_map,
    );

    let events = drain_events(&mut rx);

    let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
        panic!("expected the terminal status report, was {events:?}");
    };

    assert_eq!(report.client_order_id, None);
    assert_eq!(
        report.venue_order_id,
        VenueOrderId::new("v-linked-reduction")
    );
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.quantity, Quantity::from("0.0001"));
    assert_eq!(report.filled_qty, Quantity::from("0.0001"));
    assert_eq!(
        state.previous_filled_qty(&cid),
        fills_first.then(|| Quantity::from("0.0001"))
    );
}

#[rstest]
fn test_futures_size_changes_without_an_echo_stay_on_reconciliation_after_a_reduction() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let client_order_id = "uuid-linked-resize";
    let venue_order_id = "v-linked-resize";
    place_linked_tracked_order(
        &state,
        &emitter,
        &mut rx,
        &instruments,
        &venue_client_map,
        client_order_id,
        venue_order_id,
        dec!(0.003),
    );

    for (qty, echo) in [
        (dec!(0.002), None),
        (dec!(0.003), None),
        (dec!(0.003), Some(client_order_id)),
        (dec!(0.003), None),
    ] {
        let delta = make_open_orders_delta(
            false,
            Some("edited_by_user"),
            qty,
            Decimal::ZERO,
            echo,
            venue_order_id,
        );
        dispatch_delta(&delta, &state, &emitter, &instruments, &venue_client_map);

        let events = drain_events(&mut rx);

        if echo.is_some() {
            assert!(events.is_empty(), "expected no-op echo, was {events:?}");
            continue;
        }

        let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
            panic!("expected a reconciliation report for quantity {qty}, was {events:?}");
        };

        assert_eq!(report.client_order_id, None);
        assert_eq!(report.venue_order_id, VenueOrderId::new(venue_order_id));
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.quantity.as_decimal(), qty);
    }
}

const UNLINKED_CLIENT_ORDER_ID: &str = "uuid-unlinked";
const UNLINKED_VENUE_ORDER_ID: &str = "v-unlinked";

/// A tracked limit buy at 70,000 whose venue link a reconnect cleared, dispatched into an engine
/// harness with a margin account. Dispatch follows the events of the engine, as in the client.
struct UnlinkedOrderFixture {
    harness: ExecutionHarness,
    state: Arc<WsDispatchState>,
    emitter: ExecutionEventEmitter,
    rx: tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    venue_client_map: Arc<AtomicMap<String, ClientOrderId>>,
    venue_time: i64,
    limit_price: Option<Decimal>,
    /// Whether the engine has yet to process what dispatch sends.
    is_engine_behind: bool,
}

impl UnlinkedOrderFixture {
    fn new(quantity: Decimal) -> Self {
        Self::with_limit_price(quantity, Some(dec!(70000)))
    }

    /// Without a limit price the order is a stop-market order.
    fn with_limit_price(quantity: Decimal, limit_price: Option<Decimal>) -> Self {
        let instrument = make_futures_perpetual();
        let (emitter, rx) = test_emitter();
        let harness = ExecutionHarness::new(
            emitter.trader_id(),
            *KRAKEN_CLIENT_ID,
            account_id(),
            instrument.clone(),
        );
        let total = Money::from("100000 USD");
        let account_state = AccountState::new(
            account_id(),
            AccountType::Margin,
            vec![AccountBalance::new(total, Money::from("0 USD"), total)],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );
        let mut order = OrderTestBuilder::new(if limit_price.is_some() {
            OrderType::Limit
        } else {
            OrderType::StopMarket
        });
        order
            .trader_id(emitter.trader_id())
            .strategy_id(StrategyId::from("EXEC_TESTER-001"))
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::new(UNLINKED_CLIENT_ORDER_ID))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(quantity.to_string().as_str()));

        if let Some(price) = limit_price {
            order.price(Price::from_decimal_dp(price, 1).unwrap());
        } else {
            order.trigger_price(Price::from("70000.0"));
        }
        let order = order.build();
        let submitted = TestOrderEventStubs::submitted(&order, account_id());
        {
            let mut cache = harness.cache().borrow_mut();
            cache
                .add_account(AccountAny::Margin(MarginAccount::new(account_state, false)))
                .unwrap();
            cache
                .add_order(order, None, Some(*KRAKEN_CLIENT_ID), false)
                .unwrap();
            cache.update_order(&submitted).unwrap();
        }
        let state = Arc::new(WsDispatchState::new());
        let observer = Arc::clone(&state);
        msgbus::subscribe_order_events(
            "events.order.*".into(),
            TypedHandler::from(move |event: &OrderEventAny| observer.observe_order_event(event)),
            Some(10),
        );

        let mut fixture = Self {
            harness,
            state,
            emitter,
            rx,
            instruments: instruments_with(instrument),
            venue_client_map: empty_string_map(),
            venue_time: 0,
            limit_price,
            is_engine_behind: false,
        };
        let cid = register_tracked_identity(
            &fixture.state,
            UNLINKED_CLIENT_ORDER_ID,
            &quantity.to_string(),
        );
        fixture.delta(&make_open_orders_delta(
            false,
            Some("new_placed_order_by_user"),
            quantity,
            Decimal::ZERO,
            Some(UNLINKED_CLIENT_ORDER_ID),
            UNLINKED_VENUE_ORDER_ID,
        ));
        // As a reconnect does
        fixture
            .state
            .delta_snapshots
            .get_mut(&cid)
            .unwrap()
            .venue_order_id = None;

        assert_eq!(fixture.order().status(), OrderStatus::Accepted);

        fixture
    }

    /// Sets the venue time of the frames that follow.
    fn at(&mut self, venue_time: i64) -> &mut Self {
        self.venue_time = venue_time;
        self
    }

    /// Dispatches a working update without a client order ID, which goes to reconciliation.
    fn report(&mut self, open: Decimal, filled: Decimal) {
        self.delta(&make_open_orders_delta(
            false,
            None,
            open,
            filled,
            None,
            UNLINKED_VENUE_ORDER_ID,
        ));
    }

    /// Dispatches an edit that echoes the client order ID, which updates the tracked order.
    fn echoed_edit(&mut self, open: Decimal, filled: Decimal) {
        self.delta(&make_open_orders_delta(
            false,
            Some("edited_by_user"),
            open,
            filled,
            Some(UNLINKED_CLIENT_ORDER_ID),
            UNLINKED_VENUE_ORDER_ID,
        ));
    }

    fn delta(&mut self, delta: &KrakenFuturesOpenOrdersDelta) {
        let mut delta = delta.clone();
        delta.order.last_update_time = self.venue_time;
        delta.order.limit_price = self.limit_price;
        dispatch_delta(
            &delta,
            &self.state,
            &self.emitter,
            &self.instruments,
            &self.venue_client_map,
        );
        self.replay();
    }

    fn fill(&mut self, trade_id: &str, qty: Decimal, remaining: impl Into<Option<Decimal>>) {
        let mut fills = make_fills_delta_with_qty(
            Some(UNLINKED_CLIENT_ORDER_ID),
            UNLINKED_VENUE_ORDER_ID,
            trade_id,
            qty,
        );
        fills.fills[0].time = self.venue_time;
        fills.fills[0].remaining_order_qty = remaining.into();
        dispatch_fills(
            &fills,
            &self.state,
            &self.emitter,
            &self.instruments,
            &self.venue_client_map,
        );
        self.replay();
    }

    /// Leaves the engine order awaiting the venue's answer to a cancel or a modify command.
    fn pend_command(&self, is_cancel: bool) {
        let order = self.order();
        let pending = if is_cancel {
            OrderEventAny::PendingCancel(
                OrderPendingCancelSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .account_id(account_id())
                    .build(),
            )
        } else {
            OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .account_id(account_id())
                    .build(),
            )
        };
        self.harness.exec_engine().borrow_mut().process(&pending);
    }

    /// Cancels the engine order as the in-flight check does when a cancel command times out.
    fn time_out_cancel(&self) {
        self.pend_command(true);

        let order = self.order();
        let canceled = OrderCanceledSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .reconciliation(true)
            .account_id(account_id())
            .build();
        self.harness
            .exec_engine()
            .borrow_mut()
            .process(&OrderEventAny::Canceled(canceled));
    }

    /// Reconciles the order as a check reads it, which dispatch does not see.
    fn check_order(&self, status: OrderStatus, open: Decimal, filled: Decimal) {
        let quantity = |value: Decimal| Quantity::from_decimal_dp(value, 4).unwrap();
        let ts_last = UnixNanos::from_millis(self.venue_time as u64);
        let report = OrderStatusReport::new(
            account_id(),
            InstrumentId::from(FUTURES_INSTRUMENT_ID),
            Some(ClientOrderId::new(UNLINKED_CLIENT_ORDER_ID)),
            VenueOrderId::new(UNLINKED_VENUE_ORDER_ID),
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
            status,
            quantity(open + filled),
            quantity(filled),
            UnixNanos::default(),
            ts_last,
            ts_last,
            None,
        )
        .with_price(Price::from("70000.0"));
        self.harness
            .exec_engine()
            .borrow_mut()
            .reconcile_execution_report(&ExecutionReport::Order(Box::new(report)));
    }

    fn play(&mut self, steps: &[Step]) {
        let units = |value: i64| Decimal::new(value * 10, 4);

        for (index, step) in steps.iter().enumerate() {
            match *step {
                Report(venue_time, open, filled) => {
                    self.at(venue_time).report(units(open), units(filled));
                }
                Edit(venue_time, open, filled) => {
                    self.at(venue_time).echoed_edit(units(open), units(filled));
                }
                Cancel(venue_time, open, filled) => {
                    self.at(venue_time).delta(&make_open_orders_delta(
                        true,
                        Some("cancelled_by_user"),
                        units(open),
                        units(filled),
                        None,
                        UNLINKED_VENUE_ORDER_ID,
                    ));
                }
                Fill(venue_time, qty, remaining) => self.at(venue_time).fill(
                    &format!("trade-interleaved-{index}"),
                    units(qty),
                    units(remaining),
                ),
                Check(venue_time, open, filled) => {
                    let status = if filled == 0 {
                        OrderStatus::Accepted
                    } else {
                        OrderStatus::PartiallyFilled
                    };
                    self.at(venue_time)
                        .check_order(status, units(open), units(filled));
                }
                CheckCanceled(venue_time, open, filled) => self.at(venue_time).check_order(
                    OrderStatus::Canceled,
                    units(open),
                    units(filled),
                ),
                PendCancel => self.pend_command(true),
                TimeOutCancel => self.time_out_cancel(),
                EngineBehind => self.is_engine_behind = true,
                EngineCatchesUp => {
                    self.is_engine_behind = false;
                    self.replay();
                }
            }
        }
    }

    fn assert_units(&self, (status, quantity, filled_qty): (OrderStatus, i64, i64)) {
        let units = |value: i64| Decimal::new(value * 10, 4).to_string();
        self.assert_order(status, &units(quantity), &units(filled_qty));
    }

    fn replay(&mut self) {
        if self.is_engine_behind {
            return;
        }

        let mut engine = self.harness.exec_engine().borrow_mut();

        for event in drain_events(&mut self.rx) {
            match event {
                ExecutionEvent::Report(report) => engine.reconcile_execution_report(&report),
                ExecutionEvent::Order(event) => engine.process(&event),
                other => panic!("expected a report or an order event, received {other:?}"),
            }
        }
    }

    fn order(&self) -> OrderAny {
        self.harness
            .cache()
            .borrow()
            .order(&ClientOrderId::new(UNLINKED_CLIENT_ORDER_ID))
            .unwrap()
            .clone()
    }

    fn assert_order(&self, status: OrderStatus, quantity: &str, filled_qty: &str) {
        let order = self.order();

        assert_eq!(
            (order.status(), order.quantity(), order.filled_qty()),
            (status, Quantity::from(quantity), Quantity::from(filled_qty)),
        );
    }

    fn is_dispatch_closed(&self) -> bool {
        let client_order_id = ClientOrderId::new(UNLINKED_CLIENT_ORDER_ID);
        self.state.filled_orders.contains(&client_order_id)
            && self.state.lookup_identity(&client_order_id).is_none()
    }
}

/// A status report without a client order ID for a tracked order without a venue link reaches
/// reconciliation, which infers the fills it states. The engine counts each fill once, whether
/// the report states it before or after its frame arrives.
#[rstest]
fn test_futures_unlinked_order_counts_a_reported_fill_once(
    #[values(true, false)] report_first: bool,
    #[values(false, true)] is_cancel: bool,
    #[values(true, false)] upsized: bool,
) {
    let mut fixture = UnlinkedOrderFixture::new(if upsized { dec!(0.0002) } else { dec!(0.0004) });

    if upsized {
        fixture.delta(&make_open_orders_delta(
            false,
            None,
            dec!(0.0004),
            Decimal::ZERO,
            None,
            UNLINKED_VENUE_ORDER_ID,
        ));
    }
    fixture.fill("trade-unlinked-1", dec!(0.0002), dec!(0.0002));

    let report = make_open_orders_delta(
        is_cancel,
        is_cancel.then_some("cancelled_by_user"),
        dec!(0.0001),
        dec!(0.0003),
        None,
        UNLINKED_VENUE_ORDER_ID,
    );

    if report_first {
        fixture.delta(&report);
        fixture.fill("trade-unlinked-2", dec!(0.0001), dec!(0.0001));
    } else {
        fixture.fill("trade-unlinked-2", dec!(0.0001), dec!(0.0001));
        fixture.delta(&report);
    }

    let order = fixture.order();
    let expected_status = if is_cancel {
        OrderStatus::Canceled
    } else {
        OrderStatus::PartiallyFilled
    };

    assert_eq!(
        (order.status(), order.quantity(), order.filled_qty()),
        (
            expected_status,
            Quantity::from("0.0004"),
            Quantity::from("0.0003"),
        ),
    );

    if is_cancel {
        return;
    }

    fixture.fill("trade-unlinked-3", dec!(0.0001), Decimal::ZERO);

    let order = fixture.order();

    assert_eq!(
        (order.status(), order.filled_qty()),
        (OrderStatus::Filled, Quantity::from("0.0004")),
    );
    assert!(
        order
            .trade_ids()
            .contains(&&TradeId::new("trade-unlinked-3"))
    );
}

/// Reconciliation infers a fill of a tracked order without a venue link that the stream never
/// delivers from the next status report, and the order's later fill still counts.
#[rstest]
fn test_futures_unlinked_order_infers_a_fill_the_stream_missed() {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0004));
    fixture.fill("trade-missed-1", dec!(0.0002), dec!(0.0002));
    fixture.delta(&make_open_orders_delta(
        false,
        None,
        dec!(0.0001),
        dec!(0.0003),
        None,
        UNLINKED_VENUE_ORDER_ID,
    ));

    assert_eq!(fixture.order().filled_qty(), Quantity::from("0.0003"));

    fixture.fill("trade-missed-3", dec!(0.0001), Decimal::ZERO);

    let order = fixture.order();

    assert_eq!(
        (order.status(), order.filled_qty()),
        (OrderStatus::Filled, Quantity::from("0.0004")),
    );
    assert!(order.trade_ids().contains(&&TradeId::new("trade-missed-3")));
}

/// A fill that completes an order at its tracked size while the venue shows more open raises the
/// order's size first, so the engine keeps the order working and applies its later fills.
#[rstest]
fn test_futures_fill_ahead_of_the_upsize_update_keeps_the_order_working(
    #[values("report", "echo", "lost")] update: &str,
    #[values(0, 10)] time_step: i64,
) {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0002));

    fixture
        .at(time_step)
        .fill("trade-ahead-1", dec!(0.0002), dec!(0.0002));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0002");

    match update {
        "report" => fixture.report(dec!(0.0002), dec!(0.0002)),
        "echo" => fixture.echoed_edit(dec!(0.0002), dec!(0.0002)),
        _ => {}
    }
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0002");

    fixture
        .at(2 * time_step)
        .fill("trade-ahead-2", dec!(0.0001), dec!(0.0001));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0003");

    fixture
        .at(3 * time_step)
        .fill("trade-ahead-3", dec!(0.0001), Decimal::ZERO);
    fixture.assert_order(OrderStatus::Filled, "0.0004", "0.0004");
    assert!(fixture.is_dispatch_closed());
}

/// A single fill larger than the tracked size raises it, so the engine does not refuse the fill
/// as an overfill.
#[rstest]
#[case::working(dec!(0.0001), OrderStatus::PartiallyFilled, "0.0004")]
#[case::complete(Decimal::ZERO, OrderStatus::Filled, "0.0003")]
fn test_futures_fill_past_the_tracked_size_applies_ahead_of_the_upsize_update(
    #[case] remaining: Decimal,
    #[case] status: OrderStatus,
    #[case] quantity: &str,
) {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0002));

    fixture.fill("trade-past", dec!(0.0003), remaining);

    fixture.assert_order(status, quantity, "0.0003");
    assert_eq!(fixture.is_dispatch_closed(), remaining.is_zero());
}

/// The latest execution states the open quantity of an order upsized after an earlier fill, which
/// left less open.
#[rstest]
fn test_futures_fill_ahead_of_the_upsize_update_raises_a_partly_filled_order() {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0002));
    fixture
        .at(10)
        .fill("trade-partly-1", dec!(0.0001), dec!(0.0001));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0002", "0.0001");

    fixture
        .at(20)
        .fill("trade-partly-2", dec!(0.0001), dec!(0.0002));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0002");

    fixture.at(10).report(dec!(0.0001), dec!(0.0001));
    fixture.at(15).report(dec!(0.0003), dec!(0.0001));
    fixture.at(20).report(dec!(0.0002), dec!(0.0002));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0002");

    fixture
        .at(30)
        .fill("trade-partly-3", dec!(0.0001), dec!(0.0001));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0003");

    fixture
        .at(40)
        .fill("trade-partly-4", dec!(0.0001), Decimal::ZERO);
    fixture.assert_order(OrderStatus::Filled, "0.0004", "0.0004");
}

/// No update follows the fill that completes an order, so a size reduction that arrives after that
/// fill still reaches reconciliation.
#[rstest]
fn test_futures_reduction_behind_the_completing_fill_reaches_reconciliation() {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0002));
    fixture
        .at(20)
        .fill("trade-reduced", dec!(0.0001), Decimal::ZERO);
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0002", "0.0001");

    fixture.at(10).report(dec!(0.0001), Decimal::ZERO);

    fixture.assert_order(OrderStatus::Filled, "0.0001", "0.0001");
}

/// A step of an order's life. The quantities are ten size increments each, since reconciliation
/// tolerates a difference of one increment between the reported and the recorded fills.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// Working update without a client order ID: venue time, open and filled quantity.
    Report(i64, i64, i64),
    /// Edit that echoes the client order ID: venue time, open and filled quantity.
    Edit(i64, i64, i64),
    /// Cancellation without a client order ID: venue time, open and filled quantity.
    Cancel(i64, i64, i64),
    /// Fill: venue time, quantity and remaining open quantity.
    Fill(i64, i64, i64),
    /// Open-order check, which dispatch does not see: venue time, open and filled quantity.
    Check(i64, i64, i64),
    /// Check that finds the order canceled: venue time, open and filled quantity.
    CheckCanceled(i64, i64, i64),
    /// The engine awaits the venue's answer to a cancel command.
    PendCancel,
    /// The engine cancels the order after its cancel command times out.
    TimeOutCancel,
    /// The engine stops processing what dispatch sends, which a check and a timeout overtake.
    EngineBehind,
    /// The engine processes what dispatch sent.
    EngineCatchesUp,
}

use Step::{
    Cancel, Check, CheckCanceled, Edit, EngineBehind, EngineCatchesUp, Fill, PendCancel, Report,
    TimeOutCancel,
};

/// The engine ends at the venue's size and filled quantity when the two feeds interleave, whether
/// or not it keeps up with dispatch.
#[rstest]
#[case::upsize_behind_a_fill(
    2,
    &[Fill(20, 1, 3), Report(10, 4, 0), Fill(30, 1, 2), Fill(40, 1, 1), Fill(50, 1, 0)],
    (OrderStatus::Filled, 4, 4),
)]
#[case::upsize_behind_a_fill_then_one_fill_past_the_size(
    2,
    &[Fill(20, 1, 3), Report(10, 4, 0), Fill(30, 3, 0)],
    (OrderStatus::Filled, 4, 4),
)]
#[case::two_upsizes_behind_a_fill(
    2,
    &[
        Report(10, 4, 0),
        Fill(30, 2, 4),
        Report(20, 6, 0),
        Fill(40, 2, 2),
        Report(30, 4, 2),
        Report(40, 2, 4),
        Fill(50, 2, 0),
    ],
    (OrderStatus::Filled, 6, 6),
)]
#[case::upsize_behind_the_fill_after_a_reported_fill(
    8,
    &[
        Report(10, 6, 2),
        Fill(10, 2, 6),
        Fill(20, 2, 6),
        Report(15, 8, 2),
        Fill(30, 4, 2),
        Fill(40, 2, 0),
    ],
    (OrderStatus::Filled, 10, 10),
)]
#[case::old_size_behind_the_raise(
    2,
    &[Fill(10, 1, 1), Fill(20, 1, 2), Report(10, 1, 1), Fill(40, 1, 0), Fill(30, 1, 1)],
    (OrderStatus::Filled, 4, 4),
)]
#[case::upsize_in_the_millisecond_of_a_reported_fill(
    4,
    &[Report(10, 1, 3), Report(10, 2, 3), Fill(10, 3, 1)],
    (OrderStatus::PartiallyFilled, 5, 3),
)]
#[case::two_reports_before_their_fills_newest_first(
    4,
    &[Report(10, 3, 1), Report(20, 2, 2), Fill(20, 1, 2), Fill(10, 1, 3)],
    (OrderStatus::PartiallyFilled, 4, 2),
)]
#[case::report_between_its_fills_newest_first(
    6,
    &[Report(10, 4, 2), Fill(20, 1, 3), Report(15, 4, 2), Fill(10, 2, 4)],
    (OrderStatus::PartiallyFilled, 6, 3),
)]
#[case::upsize_behind_the_last_fill_newest_first(
    2,
    &[Fill(30, 1, 0), Report(10, 4, 0), Fill(20, 3, 1)],
    (OrderStatus::Filled, 4, 4),
)]
#[case::upsize_behind_the_last_fill_before_a_reported_fill(
    4,
    &[
        Report(10, 2, 2),
        Fill(40, 1, 0),
        Report(20, 4, 2),
        Fill(10, 2, 2),
        Fill(30, 3, 1),
    ],
    (OrderStatus::Filled, 6, 6),
)]
#[case::upsize_in_the_millisecond_of_a_reported_fill_behind_the_last_fill(
    4,
    &[Report(10, 1, 3), Fill(20, 3, 0), Report(10, 3, 3), Fill(10, 3, 1)],
    (OrderStatus::Filled, 6, 6),
)]
#[case::fill_in_the_millisecond_after_a_report_behind_the_last_fill(
    6,
    &[Fill(30, 2, 0), Report(20, 3, 3), Fill(20, 1, 2)],
    (OrderStatus::PartiallyFilled, 6, 4),
)]
#[case::reported_fills_behind_their_report_while_the_engine_is_behind(
    4,
    &[
        EngineBehind,
        Report(20, 2, 2),
        Fill(10, 1, 3),
        Fill(20, 1, 2),
        EngineCatchesUp,
        Report(30, 1, 3),
        Fill(30, 1, 1),
    ],
    (OrderStatus::PartiallyFilled, 4, 3),
)]
#[case::upsize_behind_a_fill_after_an_edit_undid_an_update_while_the_engine_was_behind(
    1,
    &[
        EngineBehind,
        Report(10, 5, 0),
        Edit(20, 2, 0),
        EngineCatchesUp,
        Fill(40, 2, 2),
        Fill(50, 1, 1),
    ],
    (OrderStatus::PartiallyFilled, 4, 3),
)]
#[case::last_fill_behind_a_reduction_while_the_engine_is_behind(
    6,
    &[
        EngineBehind,
        Fill(10, 1, 5),
        Report(20, 3, 1),
        Fill(30, 3, 0),
        EngineCatchesUp,
    ],
    (OrderStatus::Filled, 4, 4),
)]
fn test_futures_interleaved_feeds_end_at_the_venue_state(
    #[case] placed: i64,
    #[case] steps: &[Step],
    #[case] expected: (OrderStatus, i64, i64),
) {
    let mut fixture = UnlinkedOrderFixture::new(Decimal::new(placed * 10, 4));

    fixture.play(steps);

    fixture.assert_units(expected);
    assert_eq!(
        fixture.is_dispatch_closed(),
        expected.0 == OrderStatus::Filled
    );
}

/// An update older than a counted fill does not set the size, since an amendment whose update has
/// yet to arrive can have raised it again, so a fill past the stated size still counts.
#[rstest]
fn test_futures_fill_past_the_size_of_a_superseded_update_counts() {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0060));

    fixture.play(&[
        Fill(60, 1, 0),
        Report(10, 4, 0),
        Fill(30, 1, 4),
        Fill(40, 1, 3),
        Fill(50, 1, 2),
        Fill(55, 1, 1),
    ]);

    assert_eq!(fixture.order().filled_qty(), Quantity::from("0.0050"));
}

/// The engine ends at the venue's size and filled quantity when an open-order check reconciles
/// fills or a size dispatch has not seen. Each fill counts once, and a fill that neither the check
/// nor the stream delivered is still inferred from a later update.
#[rstest]
#[case::fills_short_of_the_size(
    2,
    &[Check(20, 4, 2), Fill(30, 1, 3), Fill(40, 1, 2)],
    (OrderStatus::PartiallyFilled, 6, 4),
)]
#[case::fills_to_the_size(
    2,
    &[Check(20, 4, 2), Fill(30, 1, 3), Fill(40, 1, 2), Fill(50, 2, 0)],
    (OrderStatus::Filled, 6, 6),
)]
#[case::unseen_upsize_after_the_check(
    4,
    &[Check(20, 2, 2), Fill(30, 1, 3), Fill(40, 1, 2)],
    (OrderStatus::PartiallyFilled, 6, 4),
)]
#[case::unseen_upsize_after_the_check_during_a_pending_cancel(
    4,
    &[PendCancel, Check(20, 4, 2), Fill(30, 1, 3), Fill(40, 1, 2)],
    (OrderStatus::PendingCancel, 6, 4),
)]
#[case::checked_fills_arrive_late(
    2,
    &[Check(20, 4, 2), Fill(10, 1, 5), Fill(20, 1, 4), Fill(30, 1, 3)],
    (OrderStatus::PartiallyFilled, 6, 3),
)]
#[case::one_checked_fill_arrived_first(
    2,
    &[Fill(10, 1, 5), Check(20, 4, 2), Fill(20, 1, 4), Fill(30, 1, 3)],
    (OrderStatus::PartiallyFilled, 6, 3),
)]
#[case::checked_fill_after_an_earlier_update(
    2,
    &[Report(10, 5, 1), Fill(10, 1, 5), Check(20, 3, 3), Fill(20, 2, 3), Fill(30, 1, 2)],
    (OrderStatus::PartiallyFilled, 6, 4),
)]
#[case::earlier_update_behind_the_check(
    2,
    &[Check(20, 4, 2), Report(10, 5, 1), Fill(10, 1, 5), Fill(20, 1, 4), Fill(30, 1, 3)],
    (OrderStatus::PartiallyFilled, 6, 3),
)]
#[case::missed_fill_after_the_check(
    2,
    &[Check(20, 4, 2), Fill(30, 1, 3), Report(40, 2, 4), Fill(50, 1, 1)],
    (OrderStatus::PartiallyFilled, 6, 5),
)]
#[case::check_behind_an_upsize(
    2,
    &[Report(10, 6, 0), Check(5, 4, 0), Fill(30, 3, 3), Fill(40, 1, 2)],
    (OrderStatus::PartiallyFilled, 6, 4),
)]
#[case::check_ahead_of_a_dispatched_fill(
    2,
    &[
        EngineBehind,
        Fill(30, 1, 3),
        Check(20, 4, 2),
        EngineCatchesUp,
        Fill(40, 1, 2),
        Fill(50, 1, 1),
    ],
    (OrderStatus::PartiallyFilled, 6, 5),
)]
#[case::check_ahead_of_its_dispatched_report(
    2,
    &[
        EngineBehind,
        Report(20, 4, 2),
        Check(20, 4, 2),
        EngineCatchesUp,
        Fill(30, 1, 3),
        Fill(40, 1, 2),
    ],
    (OrderStatus::PartiallyFilled, 6, 4),
)]
fn test_futures_fills_around_an_open_order_check_end_at_the_venue_state(
    #[case] placed: i64,
    #[case] steps: &[Step],
    #[case] expected: (OrderStatus, i64, i64),
) {
    let mut fixture = UnlinkedOrderFixture::new(Decimal::new(placed * 10, 4));

    fixture.play(steps);

    fixture.assert_units(expected);
}

/// The fills of an order the engine canceled after a cancel timeout count once each. A partial fill
/// leaves the order canceled at the venue's size, and only its last fill completes it.
#[rstest]
#[case::partial_fill(
    2,
    &[TimeOutCancel, Report(20, 1, 1), Fill(20, 1, 1)],
    (OrderStatus::Canceled, 2, 1),
)]
#[case::partial_fill_ahead_of_its_update(
    2,
    &[TimeOutCancel, Fill(20, 1, 1), Report(20, 1, 1)],
    (OrderStatus::Canceled, 2, 1),
)]
#[case::last_fill(
    2,
    &[TimeOutCancel, Report(20, 1, 1), Fill(20, 1, 1), Fill(30, 1, 0)],
    (OrderStatus::Filled, 2, 2),
)]
#[case::two_updates_ahead_of_their_fills(
    4,
    &[
        TimeOutCancel,
        Report(20, 3, 1),
        Report(30, 2, 2),
        Fill(20, 1, 3),
        Fill(30, 1, 2),
    ],
    (OrderStatus::Canceled, 4, 2),
)]
#[case::upsize_after_the_timeout(
    2,
    &[
        TimeOutCancel,
        Report(20, 6, 0),
        Fill(30, 1, 5),
        Fill(40, 1, 4),
        Fill(50, 1, 3),
    ],
    (OrderStatus::Canceled, 6, 3),
)]
#[case::fill_inferred_before_the_timeout(
    2,
    &[Report(20, 1, 1), TimeOutCancel, Fill(20, 1, 1)],
    (OrderStatus::Canceled, 2, 1),
)]
#[case::update_behind_the_timeout(
    2,
    &[
        EngineBehind,
        Report(20, 1, 1),
        TimeOutCancel,
        Fill(20, 1, 1),
        EngineCatchesUp,
    ],
    (OrderStatus::Canceled, 2, 1),
)]
#[case::check_after_an_update_behind_the_timeout(
    2,
    &[
        EngineBehind,
        Report(20, 1, 1),
        TimeOutCancel,
        CheckCanceled(30, 1, 1),
        Fill(20, 1, 1),
        EngineCatchesUp,
    ],
    (OrderStatus::Canceled, 2, 1),
)]
#[case::cancellation_after_the_timeout(
    2,
    &[
        TimeOutCancel,
        EngineBehind,
        Cancel(30, 1, 1),
        Fill(20, 1, 1),
        EngineCatchesUp,
    ],
    (OrderStatus::Canceled, 2, 1),
)]
#[case::cancellation_behind_the_timeout(
    2,
    &[
        EngineBehind,
        Cancel(30, 1, 1),
        TimeOutCancel,
        Fill(20, 1, 1),
        EngineCatchesUp,
    ],
    (OrderStatus::Canceled, 2, 1),
)]
fn test_futures_fills_after_a_timed_out_cancel_end_at_the_venue_state(
    #[case] placed: i64,
    #[case] steps: &[Step],
    #[case] expected: (OrderStatus, i64, i64),
) {
    let mut fixture = UnlinkedOrderFixture::new(Decimal::new(placed * 10, 4));

    fixture.play(steps);

    fixture.assert_units(expected);
}

/// Reconciliation does not resize an order pending cancel, so an upsize reported without a client
/// order ID reaches the engine once, before a fill that would complete or overfill the old size.
#[rstest]
#[case::reported_fills_past_the_old_size(
    2,
    &[
        PendCancel,
        Report(10, 4, 1),
        Fill(10, 1, 4),
        Report(30, 3, 3),
        Fill(20, 1, 4),
        Fill(30, 1, 3),
        Fill(40, 1, 2),
    ],
    (OrderStatus::PendingCancel, 6, 4),
)]
#[case::reported_fills_at_the_old_size(
    1,
    &[PendCancel, Report(10, 3, 1), Fill(10, 1, 3)],
    (OrderStatus::PendingCancel, 4, 1),
)]
#[case::missed_fill_after_the_update_while_the_engine_is_behind(
    4,
    &[PendCancel, EngineBehind, Report(20, 4, 4), Fill(40, 1, 2), EngineCatchesUp],
    (OrderStatus::PendingCancel, 8, 5),
)]
fn test_futures_upsize_during_a_pending_cancel_keeps_the_order_open(
    #[case] placed: i64,
    #[case] steps: &[Step],
    #[case] expected: (OrderStatus, i64, i64),
) {
    let mut fixture = UnlinkedOrderFixture::new(Decimal::new(placed * 10, 4));

    fixture.play(steps);

    fixture.assert_units(expected);
    let order = fixture.order();
    let updates = order
        .events()
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Updated(_)))
        .count();
    assert_eq!(updates, 1);
}

/// A fill reconciled under its venue trade ID settles no other fill: the frame of an earlier one
/// still counts, and its own frame counts nothing more.
#[rstest]
fn test_futures_reconciled_trade_leaves_the_frame_of_an_earlier_fill_to_count() {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0060));
    let ts_event = UnixNanos::from_millis(20);
    let report = FillReport::new(
        account_id(),
        InstrumentId::from(FUTURES_INSTRUMENT_ID),
        VenueOrderId::new(UNLINKED_VENUE_ORDER_ID),
        TradeId::new("trade-reconciled-2"),
        OrderSide::Buy,
        Quantity::from("0.0010"),
        Price::from("70000.0"),
        Money::from("0 USD"),
        LiquiditySide::Maker,
        Some(ClientOrderId::new(UNLINKED_CLIENT_ORDER_ID)),
        None,
        ts_event,
        ts_event,
        None,
    );
    fixture
        .harness
        .exec_engine()
        .borrow_mut()
        .reconcile_execution_report(&ExecutionReport::Fill(Box::new(report)));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0060", "0.0010");

    fixture
        .at(10)
        .fill("trade-reconciled-1", dec!(0.0010), dec!(0.0050));
    fixture
        .at(20)
        .fill("trade-reconciled-2", dec!(0.0010), dec!(0.0040));

    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0060", "0.0020");
}

/// Fills whose venue trade IDs have the format of an inferred one count each.
#[rstest]
fn test_futures_fills_under_name_based_trade_ids_count_each() {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0060));

    fixture.at(10).fill(
        "886313e1-3b8a-5372-9b90-0c9aee199e5d",
        dec!(0.0010),
        dec!(0.0050),
    );
    fixture.at(10).fill(
        "cfbff0d1-9375-5685-968c-48ce8b15ae17",
        dec!(0.0010),
        dec!(0.0040),
    );

    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0060", "0.0020");
}

/// The raised size also applies while the engine awaits the venue's answer to its own command.
#[rstest]
fn test_futures_fill_ahead_of_the_upsize_update_applies_during_a_pending_command(
    #[values(true, false)] is_cancel: bool,
) {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0002));
    fixture.pend_command(is_cancel);

    assert_eq!(
        fixture.order().status(),
        if is_cancel {
            OrderStatus::PendingCancel
        } else {
            OrderStatus::PendingUpdate
        },
    );

    fixture
        .at(10)
        .fill("trade-pending-1", dec!(0.0002), dec!(0.0002));

    if is_cancel {
        fixture.assert_order(OrderStatus::PendingCancel, "0.0004", "0.0002");
        fixture.at(20).delta(&make_open_orders_delta(
            true,
            Some("cancelled_by_user"),
            dec!(0.0002),
            dec!(0.0002),
            Some(UNLINKED_CLIENT_ORDER_ID),
            UNLINKED_VENUE_ORDER_ID,
        ));
        fixture.assert_order(OrderStatus::Canceled, "0.0004", "0.0002");
    } else {
        fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0002");
        fixture.echoed_edit(dec!(0.0002), dec!(0.0002));
        fixture
            .at(20)
            .fill("trade-pending-2", dec!(0.0002), Decimal::ZERO);
        fixture.assert_order(OrderStatus::Filled, "0.0004", "0.0004");
    }
}

/// The engine counts every fill a deferred cancellation reports past the order's size, whatever
/// the fills report open, and then cancels the order.
#[rstest]
#[case::venue_open(Some(dec!(0.0020)), Some(dec!(0.0010)))]
#[case::venue_zero(Some(Decimal::ZERO), Some(Decimal::ZERO))]
#[case::absent(None, None)]
fn test_futures_fills_of_a_canceled_upsized_order_apply_before_the_cancellation(
    #[case] first_remaining: Option<Decimal>,
    #[case] last_remaining: Option<Decimal>,
) {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0010));

    fixture.at(30).delta(&make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0010),
        dec!(0.0020),
        Some(UNLINKED_CLIENT_ORDER_ID),
        UNLINKED_VENUE_ORDER_ID,
    ));
    fixture
        .at(10)
        .fill("trade-removed-1", dec!(0.0010), first_remaining);
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0030", "0.0010");

    fixture
        .at(20)
        .fill("trade-removed-2", dec!(0.0010), last_remaining);
    fixture.assert_order(OrderStatus::Canceled, "0.0030", "0.0020");
}

/// The open quantity on a fill older than the latest update is stale, so it neither undoes a
/// reduction to the filled quantity nor keeps the order open.
#[rstest]
fn test_futures_fill_behind_a_reduction_to_the_filled_quantity_completes_the_order(
    #[values(true, false)] echoed: bool,
) {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0040));
    fixture.at(20);

    if echoed {
        fixture.echoed_edit(Decimal::ZERO, dec!(0.0020));
    } else {
        fixture.report(Decimal::ZERO, dec!(0.0020));
    }
    fixture
        .at(10)
        .fill("trade-reduced-late", dec!(0.0020), dec!(0.0020));

    fixture.assert_order(OrderStatus::Filled, "0.0020", "0.0020");
    assert!(fixture.is_dispatch_closed());
}

/// Reconciliation does not resize an order pending cancel, so dispatch applies a size whose
/// reported fills the engine would refuse at the old one.
#[rstest]
fn test_futures_fills_reported_past_the_size_apply_during_a_pending_cancel() {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0020));
    fixture.pend_command(true);

    fixture.at(30).report(dec!(0.0010), dec!(0.0030));

    assert_eq!(
        (fixture.order().quantity(), fixture.order().filled_qty()),
        (Quantity::from("0.0040"), Quantity::from("0.0030")),
    );

    fixture
        .at(20)
        .fill("trade-canceling-1", dec!(0.0020), dec!(0.0020));
    fixture
        .at(30)
        .fill("trade-canceling-2", dec!(0.0010), dec!(0.0010));
    fixture.at(40).delta(&make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0010),
        dec!(0.0030),
        Some(UNLINKED_CLIENT_ORDER_ID),
        UNLINKED_VENUE_ORDER_ID,
    ));

    fixture.assert_order(OrderStatus::Canceled, "0.0040", "0.0030");
}

/// Kraken can deliver the fills of one order out of execution order. The open quantity on a late
/// frame is stale, so it neither raises the order's size nor keeps the order open.
#[rstest]
#[case::newest_first([2, 1, 0])]
#[case::newest_then_execution_order([2, 0, 1])]
#[case::oldest_last([1, 2, 0])]
fn test_futures_fills_out_of_execution_order_complete_the_order_at_its_size(
    #[case] delivery: [usize; 3],
    #[values(0, 10)] time_step: i64,
) {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0004));
    let executions = [
        ("trade-order-1", dec!(0.0001), dec!(0.0003)),
        ("trade-order-2", dec!(0.0001), dec!(0.0002)),
        ("trade-order-3", dec!(0.0002), Decimal::ZERO),
    ];

    for index in delivery {
        let (trade_id, qty, remaining) = executions[index];
        fixture
            .at(time_step * index as i64)
            .fill(trade_id, qty, remaining);
    }

    fixture.assert_order(OrderStatus::Filled, "0.0004", "0.0004");
    assert!(fixture.is_dispatch_closed());
}

/// A fill that executed after a status report counts, even if an upsize no update has shown yet
/// leaves it the same open quantity as the fill the report states. Only the venue time tells the
/// two apart when the stream missed the first.
#[rstest]
#[case::frame_first("before_report", 10)]
#[case::frame_first_same_time("before_report", 0)]
#[case::report_first("after_report", 10)]
#[case::report_first_same_time("after_report", 0)]
#[case::frame_missed("missed", 10)]
fn test_futures_fill_after_an_unseen_upsize_counts_beside_the_reported_fill(
    #[case] first_frame: &str,
    #[case] time_step: i64,
) {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0004));
    fixture.at(time_step);

    if first_frame == "before_report" {
        fixture.fill("trade-hidden-1", dec!(0.0001), dec!(0.0003));
    }
    fixture.report(dec!(0.0003), dec!(0.0001));

    if first_frame == "after_report" {
        fixture.fill("trade-hidden-1", dec!(0.0001), dec!(0.0003));
    }
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0001");

    fixture
        .at(2 * time_step)
        .fill("trade-hidden-2", dec!(0.0001), dec!(0.0003));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0002");

    fixture.report(dec!(0.0003), dec!(0.0002));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0005", "0.0002");

    fixture
        .at(3 * time_step)
        .fill("trade-hidden-3", dec!(0.0003), Decimal::ZERO);
    fixture.assert_order(OrderStatus::Filled, "0.0005", "0.0005");
}

/// An edit that echoes the client order ID between a status report and the frame of a fill the
/// report states leaves that fill counted once, and the order's later fills still count.
#[rstest]
#[case::upsize(dec!(0.0004), dec!(0.0002), "0.0005")]
#[case::downsize(dec!(0.0006), dec!(0.0001), "0.0004")]
#[case::same_size(dec!(0.0004), dec!(0.0001), "0.0004")]
fn test_futures_reported_fill_counts_once_through_an_echoed_edit(
    #[case] placed: Decimal,
    #[case] open_after_edit: Decimal,
    #[case] quantity: &str,
    #[values(0, 10)] time_step: i64,
) {
    let mut fixture = UnlinkedOrderFixture::new(placed);
    let reported_open = placed - dec!(0.0003);
    fixture
        .at(time_step)
        .fill("trade-edit-1", dec!(0.0002), placed - dec!(0.0002));
    fixture
        .at(2 * time_step)
        .report(reported_open, dec!(0.0003));
    fixture
        .at(3 * time_step)
        .echoed_edit(open_after_edit, dec!(0.0003));
    fixture.assert_order(OrderStatus::PartiallyFilled, quantity, "0.0003");

    fixture
        .at(2 * time_step)
        .fill("trade-edit-2", dec!(0.0001), reported_open);
    fixture.assert_order(OrderStatus::PartiallyFilled, quantity, "0.0003");

    fixture
        .at(4 * time_step)
        .fill("trade-edit-3", open_after_edit, Decimal::ZERO);
    fixture.assert_order(OrderStatus::Filled, quantity, quantity);
    assert!(fixture.is_dispatch_closed());
}

/// The inferred quantity of fills the stream missed does not absorb a fill that executed after
/// the report, whether an edit that echoes the client order ID resizes the order or an upsize has
/// not arrived yet.
#[rstest]
#[case::upsize(dec!(0.0004), Some((20, dec!(0.0003), dec!(0.0003))), "0.0006")]
#[case::downsize(dec!(0.0006), Some((30, dec!(0.0001), dec!(0.0004))), "0.0005")]
#[case::unseen_upsize(dec!(0.0004), None, "0.0006")]
fn test_futures_fill_after_missed_fills_and_a_resize_counts(
    #[case] placed: Decimal,
    #[case] echoed_edit: Option<(i64, Decimal, Decimal)>,
    #[case] quantity: &str,
) {
    let mut fixture = UnlinkedOrderFixture::new(placed);
    fixture.at(10).report(placed - dec!(0.0003), dec!(0.0003));

    if let Some((venue_time, open, filled)) = echoed_edit {
        fixture.at(venue_time).echoed_edit(open, filled);
    }

    fixture
        .at(25)
        .fill("trade-after-gap", dec!(0.0001), dec!(0.0002));

    fixture.assert_order(OrderStatus::PartiallyFilled, quantity, "0.0004");
}

/// A fill counts for the part reconciliation did not infer when a later fill arrived before the
/// report and hid that part from it.
#[rstest]
fn test_futures_reported_fill_counts_the_part_reconciliation_did_not_infer() {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0004));
    fixture
        .at(20)
        .fill("trade-part-2", dec!(0.0001), dec!(0.0001));
    fixture.at(10).report(dec!(0.0002), dec!(0.0002));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0002");

    fixture
        .at(10)
        .fill("trade-part-1", dec!(0.0002), dec!(0.0002));

    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0003");
}

/// Reconciliation cannot infer a fill of an order without a price, so the fill's frame applies.
#[rstest]
fn test_futures_reported_fill_without_a_price_counts_from_its_frame() {
    let mut fixture = UnlinkedOrderFixture::with_limit_price(dec!(0.0004), None);
    fixture
        .at(10)
        .fill("trade-unpriced-1", dec!(0.0002), dec!(0.0002));
    fixture.at(20).report(dec!(0.0001), dec!(0.0003));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0002");

    fixture.fill("trade-unpriced-2", dec!(0.0001), dec!(0.0001));

    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0004", "0.0003");
}

/// Dispatch tracks the size a status report states, so the fill that completes the order at that
/// size closes it, and a fill short of that size does not restate it.
#[rstest]
#[case::downsize(dec!(0.0001), "0.0002", dec!(0.0001))]
#[case::upsize(dec!(0.0005), "0.0006", dec!(0.0003))]
fn test_futures_reported_size_completes_the_order(
    #[case] reported_open: Decimal,
    #[case] quantity: &str,
    #[case] next_fill: Decimal,
) {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0004));
    fixture
        .at(10)
        .fill("trade-size-1", dec!(0.0001), dec!(0.0003));
    fixture.at(20).report(reported_open, dec!(0.0001));
    fixture
        .at(30)
        .fill("trade-size-2", next_fill, reported_open - next_fill);

    if next_fill < reported_open {
        fixture.assert_order(OrderStatus::PartiallyFilled, quantity, "0.0004");
        fixture
            .at(40)
            .fill("trade-size-3", reported_open - next_fill, Decimal::ZERO);
    }

    fixture.assert_order(OrderStatus::Filled, quantity, quantity);
    assert!(fixture.is_dispatch_closed());

    let order = fixture.order();
    let updates = order
        .events()
        .into_iter()
        .filter(|event| matches!(event, OrderEventAny::Updated(_)))
        .count();

    assert_eq!(updates, 1);
}

/// A fill that executed by the venue time of a status report emits nothing for the quantity
/// reconciliation inferred from it. The report's open quantity places a fill of the same
/// millisecond, and a cancellation covers every fill.
#[rstest]
#[case::before(false, 9, Some(dec!(0.0001)), false, None)]
#[case::before_below_reported_open(false, 9, Some(Decimal::ZERO), false, None)]
#[case::before_absent(false, 9, None, false, None)]
#[case::same_time_at_reported_open(false, 10, Some(dec!(0.0001)), false, None)]
#[case::same_time_above_reported_open(false, 10, Some(dec!(0.0002)), false, None)]
#[case::same_time_below_reported_open(false, 10, Some(Decimal::ZERO), true, None)]
#[case::same_time_absent(false, 10, None, false, None)]
#[case::after_at_reported_open(false, 11, Some(dec!(0.0001)), true, Some("0.0005"))]
#[case::after_below_reported_open(false, 11, Some(Decimal::ZERO), true, None)]
#[case::after_absent(false, 11, None, true, None)]
#[case::canceled_before(true, 9, Some(dec!(0.0001)), false, None)]
#[case::canceled_same_time_zero(true, 10, Some(Decimal::ZERO), false, None)]
#[case::canceled_after(true, 11, Some(Decimal::ZERO), false, None)]
#[case::canceled_absent(true, 11, None, false, None)]
fn test_futures_fill_a_status_report_covers_emits_nothing(
    #[case] is_cancel: bool,
    #[case] fill_time: i64,
    #[case] remaining: Option<Decimal>,
    #[case] emitted: bool,
    #[case] raised_quantity: Option<&str>,
) {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = place_linked_tracked_order(
        &state,
        &emitter,
        &mut rx,
        &instruments,
        &venue_client_map,
        "uuid-covered",
        "v-covered",
        dec!(0.0004),
    );
    state.delta_snapshots.get_mut(&cid).unwrap().venue_order_id = None;
    let mut report = make_open_orders_delta(
        is_cancel,
        is_cancel.then_some("cancelled_by_user"),
        dec!(0.0001),
        dec!(0.0003),
        None,
        "v-covered",
    );
    report.order.last_update_time = 10;
    dispatch_delta(&report, &state, &emitter, &instruments, &venue_client_map);

    assert!(matches!(
        drain_events(&mut rx).as_slice(),
        [ExecutionEvent::Report(ExecutionReport::Order(_))]
    ));

    let mut fills = make_fills_delta(Some("uuid-covered"), "v-covered", "trade-covered");
    fills.fills[0].time = fill_time;
    fills.fills[0].remaining_order_qty = remaining;
    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);

    let mut expected = vec![];

    if let Some(quantity) = raised_quantity {
        expected.push((OrderEventType::Updated, Some(Quantity::from(quantity))));
    }

    if emitted {
        expected.push((OrderEventType::Filled, Some(Quantity::from("0.0001"))));
    }

    assert_eq!(drain_order_quantities(&mut rx), expected);
    assert_eq!(
        state.previous_filled_qty(&cid),
        Some(Quantity::from("0.0001"))
    );
}

/// What an update reported for a canceled order does not cover the fills of a later order that
/// reuses its client order ID.
#[rstest]
fn test_futures_fill_of_an_order_reusing_an_id_is_emitted_after_a_reported_cancellation() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = place_linked_tracked_order(
        &state,
        &emitter,
        &mut rx,
        &instruments,
        &venue_client_map,
        "uuid-resubmitted",
        "v-canceled",
        dec!(0.0004),
    );
    let removal = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0001),
        dec!(0.0003),
        None,
        "v-canceled",
    );
    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);

    assert!(matches!(
        drain_events(&mut rx).as_slice(),
        [ExecutionEvent::Report(ExecutionReport::Order(_))]
    ));

    register_tracked_identity(&state, "uuid-resubmitted", "0.0004");
    let fills = make_fills_delta(Some("uuid-resubmitted"), "v-resubmitted", "trade-reused");
    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);

    assert_eq!(
        drain_order_quantities(&mut rx).last(),
        Some(&(OrderEventType::Filled, Some(Quantity::from("0.0001")))),
    );
    assert_eq!(
        state.previous_filled_qty(&cid),
        Some(Quantity::from("0.0001"))
    );
}

/// A later order that reuses the client order ID of a canceled one counts only its own fills, so
/// it keeps its size and completes at it.
#[rstest]
fn test_futures_order_reusing_an_id_keeps_its_size_after_a_partly_filled_order() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = place_linked_tracked_order(
        &state,
        &emitter,
        &mut rx,
        &instruments,
        &venue_client_map,
        "uuid-resubmitted",
        "v-canceled",
        dec!(0.0004),
    );
    let mut fills = make_fills_delta(Some("uuid-resubmitted"), "v-canceled", "trade-canceled");
    fills.fills[0].qty = dec!(0.0002);
    fills.fills[0].remaining_order_qty = Some(dec!(0.0002));
    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
    let removal = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0002),
        dec!(0.0002),
        None,
        "v-canceled",
    );
    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);
    drain_events(&mut rx);

    register_tracked_identity(&state, "uuid-resubmitted", "0.0004");

    for (trade_id, remaining) in [
        ("trade-resubmitted-1", dec!(0.0002)),
        ("trade-resubmitted-2", Decimal::ZERO),
    ] {
        let mut fills = make_fills_delta(Some("uuid-resubmitted"), "v-resubmitted", trade_id);
        fills.fills[0].qty = dec!(0.0002);
        fills.fills[0].remaining_order_qty = Some(remaining);
        dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
    }

    let events: Vec<_> = drain_order_quantities(&mut rx)
        .into_iter()
        .filter(|event| event.0 != OrderEventType::Accepted)
        .collect();
    assert_eq!(
        events,
        [
            (OrderEventType::Filled, Some(Quantity::from("0.0002"))),
            (OrderEventType::Filled, Some(Quantity::from("0.0002"))),
        ],
    );
    assert!(state.filled_orders.contains(&cid));
}

/// A fill whose own update echoed the client order ID is still covered by a resize without one in
/// the same millisecond, which reports more open than the fill left.
#[rstest]
fn test_futures_fill_counts_once_when_its_echoed_update_shares_a_millisecond_with_a_resize() {
    let mut fixture = UnlinkedOrderFixture::new(dec!(0.0040));
    fixture.at(10);
    fixture.echoed_edit(dec!(0.0010), dec!(0.0030));
    fixture.report(dec!(0.0030), dec!(0.0030));
    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0060", "0.0030");

    fixture.fill("trade-shared-time", dec!(0.0030), dec!(0.0010));

    fixture.assert_order(OrderStatus::PartiallyFilled, "0.0060", "0.0030");
}

/// A status report that fails to parse never reaches reconciliation, so it states no fill.
#[rstest]
fn test_futures_fill_is_emitted_after_a_status_report_that_failed_to_parse() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::new();
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = place_linked_tracked_order(
        &state,
        &emitter,
        &mut rx,
        &instruments,
        &venue_client_map,
        "uuid-unparsed",
        "v-unparsed",
        dec!(0.0004),
    );
    state.delta_snapshots.get_mut(&cid).unwrap().venue_order_id = None;
    let mut report =
        make_open_orders_delta(false, None, dec!(0.0001), dec!(0.0003), None, "v-unparsed");
    report.order.limit_price = Some(Decimal::MAX);
    dispatch_delta(&report, &state, &emitter, &instruments, &venue_client_map);

    assert!(drain_events(&mut rx).is_empty());

    let mut fills = make_fills_delta(Some("uuid-unparsed"), "v-unparsed", "trade-unparsed");
    fills.fills[0].remaining_order_qty = Some(dec!(0.0001));
    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);

    let events = drain_events(&mut rx);

    let [ExecutionEvent::Order(OrderEventAny::Filled(filled))] = events.as_slice() else {
        panic!("expected OrderFilled, was {events:?}");
    };

    assert_eq!(filled.client_order_id, cid);
}
