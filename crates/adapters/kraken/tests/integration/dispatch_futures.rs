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

use nautilus_common::messages::{ExecutionEvent, ExecutionReport};
use nautilus_core::{AtomicMap, UnixNanos};
use nautilus_kraken::{
    common::enums::{KrakenFillType, KrakenFuturesOrderType},
    websocket::{
        dispatch::{self, OrderIdentity, WsDispatchState},
        futures::messages::{
            KrakenFuturesFeed, KrakenFuturesFill, KrakenFuturesFillsDelta, KrakenFuturesOpenOrder,
            KrakenFuturesOpenOrdersCancel, KrakenFuturesOpenOrdersDelta,
        },
    },
};
use nautilus_live::ExecutionEventEmitter;
use nautilus_model::{
    enums::{LiquiditySide, OrderSide, OrderStatus, OrderType},
    events::{OrderEventAny, order::spec::OrderPendingUpdateSpec},
    identifiers::{ClientOrderId, InstrumentId, StrategyId, Symbol, TradeId, VenueOrderId},
    instruments::{Instrument, InstrumentAny, crypto_perpetual::CryptoPerpetual},
    orders::{Order, OrderTestBuilder},
    reports::FillReport,
    types::{Currency, Money, Price, Quantity},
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

    // Simulate a prior delta echoing cid having linked v-6 to it
    let venue_client = empty_string_map();
    venue_client.insert("v-6".to_string(), cid);
    state.link_venue_order_id(cid, VenueOrderId::new("v-6"));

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

/// An open-orders delta for a venue order id no earlier delta linked, echoing a client order id
/// that is not a valid id, which another tool on the account may send, reports the order by its
/// venue order id with no client order id.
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
        state.link_venue_order_id(cid, VenueOrderId::new("v-cancel-echo"));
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
        state.link_venue_order_id(cid, VenueOrderId::new("v-invalid-echo"));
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
fn test_futures_partial_removal_without_client_id_or_link_is_skipped() {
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
) -> Option<ClientOrderId> {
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
    )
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

/// Registers a tracked order and dispatches its placement delta, which echoes the client order id
/// and so links the venue order id for later frames.
#[expect(clippy::too_many_arguments)]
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

/// A removal echoing no valid client order id closes the tracked order an earlier update linked to
/// its venue order id, once the fills feed has accounted the removal's cumulative filled, in either
/// feed order.
#[rstest]
fn test_futures_removal_without_a_valid_echo_closes_a_linked_tracked_order(
    #[values(None, Some(""), Some("   "), Some("ordre-\u{e9}t\u{e9}"))] echo: Option<&str>,
    #[values("partial_fill", "cancelled_by_user")] reason: &str,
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
        "uuid-link-removal",
        "v-link-removal",
        dec!(0.001),
    );

    let removal = make_open_orders_delta(
        true,
        Some(reason),
        dec!(0.0006),
        dec!(0.0004),
        echo,
        "v-link-removal",
    );
    let fills =
        make_fills_delta_with_qty(None, "v-link-removal", "trade-link-removal", dec!(0.0004));

    if fills_first {
        dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
        dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);
    } else {
        dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);

        let events = drain_events(&mut rx);
        assert!(
            events.is_empty(),
            "removal must wait for its fill, was {events:?}"
        );
        let pending = state.pending_removal(&cid).expect("removal parked");
        assert_eq!(pending.venue_filled, Quantity::from("0.0004"));
        assert_eq!(pending.reason.as_deref(), Some(reason));

        dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
    }

    let events = drain_events(&mut rx);
    let [
        ExecutionEvent::Order(OrderEventAny::Filled(filled)),
        ExecutionEvent::Order(OrderEventAny::Canceled(canceled)),
    ] = events.as_slice()
    else {
        panic!("expected Filled then Canceled, was {events:?}");
    };
    assert_eq!(filled.client_order_id, cid);
    assert_eq!(filled.last_qty, Quantity::from("0.0004"));
    assert_eq!(canceled.client_order_id, cid);
    assert_eq!(canceled.reason, Some(Ustr::from(reason)));
    assert!(state.lookup_identity(&cid).is_none());
    assert!(state.pending_removal(&cid).is_none());
}

/// An update echoing no valid client order id applies to the tracked order an earlier update linked
/// to its venue order id: a new limit price acknowledges a modify, and an unchanged update emits
/// nothing.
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

/// A resting order's partial-fill update echoing no valid client order id leaves the fill to the
/// fills feed, so the tracked order an earlier update linked fills exactly once, in either feed
/// order, and no status report reaches the engine.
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
    assert_eq!(
        state.previous_filled_qty(&cid),
        Some(Quantity::from("0.0005"))
    );
    assert!(state.lookup_identity(&cid).is_some());
    assert!(!state.filled_orders.contains(&cid));
}

/// A late delta echoing no client order id for an order the fills feed has filled emits nothing.
#[rstest]
#[case::partial_fill_update(false, Some("partial_fill"))]
#[case::cancel(true, Some("cancelled_by_user"))]
#[case::partial_fill_removal(true, Some("partial_fill"))]
fn test_futures_late_delta_without_an_echo_after_a_linked_full_fill_is_skipped(
    #[case] is_cancel: bool,
    #[case] reason: Option<&str>,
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
        "uuid-link-late",
        "v-link-late",
        dec!(0.001),
    );

    let fills = make_fills_delta_with_qty(None, "v-link-late", "trade-link-late", dec!(0.001));
    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
    let events = drain_events(&mut rx);
    assert!(
        matches!(
            events.as_slice(),
            [ExecutionEvent::Order(OrderEventAny::Filled(_))]
        ),
        "expected the full fill, was {events:?}"
    );
    assert!(state.filled_orders.contains(&cid));

    let late = make_open_orders_delta(
        is_cancel,
        reason,
        dec!(0.0001),
        dec!(0.0009),
        None,
        "v-link-late",
    );
    dispatch_delta(&late, &state, &emitter, &instruments, &venue_client_map);

    let events = drain_events(&mut rx);
    assert!(events.is_empty(), "expected no events, was {events:?}");
}

/// A delta echoing no client order id for an order with no tracked identity is reported with the
/// client order id an echoing frame linked while the order was tracked, and with none for an
/// order this client never tracked. A partial-fill removal for such an order is still skipped.
#[rstest]
#[case::external_cancel(false, "cancelled_by_user", true)]
#[case::external_partial_fill_removal(false, "partial_fill", false)]
#[case::closed_tracked_cancel(true, "cancelled_by_user", true)]
fn test_futures_delta_without_an_echo_for_a_linked_untracked_order(
    #[case] was_tracked: bool,
    #[case] reason: &str,
    #[case] expect_report: bool,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = ClientOrderId::new("uuid-link-untracked");

    if was_tracked {
        place_linked_tracked_order(
            &state,
            &emitter,
            &mut rx,
            &instruments,
            &venue_client_map,
            "uuid-link-untracked",
            "v-link-untracked",
            dec!(0.001),
        );
        let cancel = make_open_orders_delta(
            true,
            Some("cancelled_by_user"),
            dec!(0.001),
            Decimal::ZERO,
            Some("uuid-link-untracked"),
            "v-link-untracked",
        );
        dispatch_delta(&cancel, &state, &emitter, &instruments, &venue_client_map);
        let events = drain_events(&mut rx);
        assert!(
            matches!(
                events.as_slice(),
                [ExecutionEvent::Order(OrderEventAny::Canceled(_))]
            ),
            "expected the tracked cancel, was {events:?}"
        );
        assert!(state.lookup_identity(&cid).is_none());
    } else {
        let placement = make_open_orders_delta(
            false,
            Some("new_placed_order_by_user"),
            dec!(0.001),
            Decimal::ZERO,
            Some("uuid-link-untracked"),
            "v-link-untracked",
        );
        dispatch_delta(
            &placement,
            &state,
            &emitter,
            &instruments,
            &venue_client_map,
        );
        let events = drain_events(&mut rx);
        assert!(
            matches!(
                events.as_slice(),
                [ExecutionEvent::Report(ExecutionReport::Order(_))]
            ),
            "expected the external placement report, was {events:?}"
        );
    }
    assert_eq!(venue_client_map.load().get("v-link-untracked"), Some(&cid));

    let removal = make_open_orders_delta(
        true,
        Some(reason),
        dec!(0.0006),
        dec!(0.0004),
        None,
        "v-link-untracked",
    );
    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);

    let events = drain_events(&mut rx);
    if expect_report {
        let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
            panic!("expected an order status report, was {events:?}");
        };
        assert_eq!(report.client_order_id, was_tracked.then_some(cid));
        assert_eq!(
            report.venue_order_id,
            VenueOrderId::from("v-link-untracked")
        );
        assert_eq!(report.order_status, OrderStatus::Canceled);
    } else {
        assert!(events.is_empty(), "expected no events, was {events:?}");
    }
}

/// A `full_fill` removal echoing no client order id leaves a linked tracked order for the fills
/// feed to close.
#[rstest]
fn test_futures_full_fill_removal_without_an_echo_for_a_linked_tracked_order_is_skipped() {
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
        "uuid-link-full",
        "v-link-full",
        dec!(0.001),
    );

    let removal = make_open_orders_delta(
        true,
        Some("full_fill"),
        Decimal::ZERO,
        dec!(0.001),
        None,
        "v-link-full",
    );
    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);

    let events = drain_events(&mut rx);
    assert!(events.is_empty(), "expected no events, was {events:?}");
    assert!(state.lookup_identity(&cid).is_some());
    assert!(state.pending_removal(&cid).is_none());
}

/// Passes dispatch the real fills the engine holds for an order after applying or voiding a fill,
/// each as a trade ID and the quantity it holds, as the client's order-event subscription does.
fn apply_engine_fills(
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    client_order_id: ClientOrderId,
    held_fills: &[(&str, &str)],
) {
    let held_fills: Vec<(TradeId, Quantity)> = held_fills
        .iter()
        .map(|(trade_id, qty)| (TradeId::new(*trade_id), Quantity::from(*qty)))
        .collect();
    dispatch::futures::fill_applied(
        client_order_id,
        &held_fills,
        state,
        emitter,
        account_id(),
        UnixNanos::default(),
    );
}

/// A removal closes a linked tracked order at once when the engine already holds the removal's
/// cumulative filled quantity, as after reconciliation applied a fill the fills feed missed,
/// whether or not the removal echoes a valid client order id.
#[rstest]
fn test_futures_removal_after_an_applied_fill_closes_a_linked_tracked_order(
    #[values(
        None,
        Some(""),
        Some("   "),
        Some("ordre-\u{e9}t\u{e9}"),
        Some("uuid-link-applied")
    )]
    echo: Option<&str>,
    #[values("partial_fill", "cancelled_by_user")] reason: &str,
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
        "uuid-link-applied",
        "v-link-applied",
        dec!(0.001),
    );

    apply_engine_fills(&state, &emitter, cid, &[("trade-recon", "0.0004")]);
    let events = drain_events(&mut rx);
    assert!(
        events.is_empty(),
        "an applied fill without a removal emits nothing, was {events:?}"
    );

    let removal = make_open_orders_delta(
        true,
        Some(reason),
        dec!(0.0006),
        dec!(0.0004),
        echo,
        "v-link-applied",
    );
    assert_eq!(
        dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map),
        None
    );

    let events = drain_events(&mut rx);
    let [ExecutionEvent::Order(OrderEventAny::Canceled(canceled))] = events.as_slice() else {
        panic!("expected only Canceled, was {events:?}");
    };
    assert_eq!(canceled.client_order_id, cid);
    assert_eq!(canceled.reason, Some(Ustr::from(reason)));
    assert!(state.lookup_identity(&cid).is_none());
    assert!(state.pending_removal(&cid).is_none());
}

/// A removal parked for a fill the fills feed has not delivered closes the order, with the
/// removal's reason, event time and venue order id, once the real fills the engine holds cover
/// the removal's cumulative filled quantity, and keeps waiting while they hold less.
#[rstest]
fn test_futures_parked_removal_closes_once_the_engine_holds_its_fill(
    #[values(None, Some("uuid-link-parked"))] echo: Option<&str>,
    #[values("partial_fill", "cancelled_by_user")] reason: &str,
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
        "uuid-link-parked",
        "v-link-parked",
        dec!(0.001),
    );

    let mut removal = make_open_orders_delta(
        true,
        Some(reason),
        dec!(0.0006),
        dec!(0.0004),
        echo,
        "v-link-parked",
    );
    removal.order.last_update_time = 1_765_185_437_003;
    assert_eq!(
        dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map),
        Some(cid)
    );
    apply_engine_fills(&state, &emitter, cid, &[("trade-recon-1", "0.0003")]);

    let events = drain_events(&mut rx);
    assert!(
        events.is_empty(),
        "removal must wait while the engine holds less than its fill, was {events:?}"
    );
    assert!(state.pending_removal(&cid).is_some());

    apply_engine_fills(
        &state,
        &emitter,
        cid,
        &[("trade-recon-1", "0.0003"), ("trade-recon-2", "0.0001")],
    );

    let events = drain_events(&mut rx);
    let [ExecutionEvent::Order(OrderEventAny::Canceled(canceled))] = events.as_slice() else {
        panic!("expected only Canceled, was {events:?}");
    };
    assert_eq!(canceled.client_order_id, cid);
    assert_eq!(canceled.reason, Some(Ustr::from(reason)));
    assert_eq!(
        canceled.ts_event,
        UnixNanos::from(1_765_185_437_003_000_000)
    );
    assert_eq!(
        canceled.venue_order_id,
        Some(VenueOrderId::new("v-link-parked"))
    );
    assert!(state.lookup_identity(&cid).is_none());
    assert!(state.pending_removal(&cid).is_none());
}

/// When the engine holds part of a removal's cumulative fill as a real fill the fills feed missed,
/// a fills-feed fill of the rest covers the removal, which closes the order behind that fill, and
/// the engine later reporting the stream's fill counts it once.
#[rstest]
fn test_futures_removal_closes_once_a_stream_fill_adds_the_rest_of_its_fill() {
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
        "uuid-link-mixed",
        "v-link-mixed",
        dec!(0.001),
    );

    apply_engine_fills(&state, &emitter, cid, &[("trade-recon", "0.0001")]);
    let removal = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0006),
        dec!(0.0004),
        None,
        "v-link-mixed",
    );
    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);
    assert!(drain_events(&mut rx).is_empty());
    assert!(state.pending_removal(&cid).is_some());

    let fills = make_fills_delta_with_qty(None, "v-link-mixed", "trade-link-mixed", dec!(0.0003));
    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);

    let events = drain_events(&mut rx);
    let [
        ExecutionEvent::Order(OrderEventAny::Filled(filled)),
        ExecutionEvent::Order(OrderEventAny::Canceled(canceled)),
    ] = events.as_slice()
    else {
        panic!("expected the remainder's Filled then Canceled, was {events:?}");
    };
    assert_eq!(filled.last_qty, Quantity::from("0.0003"));
    assert_eq!(canceled.client_order_id, cid);
    assert!(state.lookup_identity(&cid).is_none());
}

/// A cancellation waits once the engine voids a fill this stream sent, since the venue's
/// cumulative fill then holds a fill the engine does not, and closes once a real fill the engine
/// holds covers it.
#[rstest]
fn test_futures_removal_waits_once_the_engine_voids_a_stream_fill(
    #[values(None, Some("uuid-link-voided"))] echo: Option<&str>,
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
        "uuid-link-voided",
        "v-link-voided",
        dec!(0.001),
    );
    let fills = make_fills_delta_with_qty(None, "v-link-voided", "trade-link-voided", dec!(0.0004));
    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
    assert!(matches!(
        drain_events(&mut rx).as_slice(),
        [ExecutionEvent::Order(OrderEventAny::Filled(_))]
    ));

    apply_engine_fills(&state, &emitter, cid, &[("trade-link-voided", "0.0000")]);
    let removal = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0006),
        dec!(0.0004),
        echo,
        "v-link-voided",
    );

    assert_eq!(
        dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map),
        Some(cid)
    );
    let events = drain_events(&mut rx);
    assert!(events.is_empty(), "removal must wait, was {events:?}");
    assert!(state.pending_removal(&cid).is_some());

    apply_engine_fills(
        &state,
        &emitter,
        cid,
        &[("trade-link-voided", "0.0000"), ("trade-recon", "0.0004")],
    );

    let events = drain_events(&mut rx);
    let [ExecutionEvent::Order(OrderEventAny::Canceled(canceled))] = events.as_slice() else {
        panic!("expected only Canceled, was {events:?}");
    };
    assert_eq!(canceled.client_order_id, cid);
}

/// Once the engine holds one of a tracked order's fills, a removal that closes the order sends no
/// acceptance, even when no placement delta reached dispatch.
#[rstest]
fn test_futures_removal_after_an_applied_fill_sends_no_acceptance() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let cid = register_tracked_identity(&state, "uuid-unplaced", "0.001");

    apply_engine_fills(&state, &emitter, cid, &[("trade-recon", "0.0004")]);
    let removal = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0006),
        dec!(0.0004),
        Some("uuid-unplaced"),
        "v-unplaced",
    );
    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);

    let events = drain_events(&mut rx);
    let [ExecutionEvent::Order(OrderEventAny::Canceled(canceled))] = events.as_slice() else {
        panic!("expected only Canceled, was {events:?}");
    };
    assert_eq!(canceled.client_order_id, cid);
}

/// A fill the engine applies after the fills feed already closed the order through its parked
/// removal emits nothing more.
#[rstest]
fn test_futures_applied_fill_after_the_stream_closed_the_order_emits_nothing() {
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
        "uuid-link-stream",
        "v-link-stream",
        dec!(0.001),
    );

    let removal = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0006),
        dec!(0.0004),
        None,
        "v-link-stream",
    );
    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);
    let fills = make_fills_delta_with_qty(None, "v-link-stream", "trade-link-stream", dec!(0.0004));
    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);

    let events = drain_events(&mut rx);
    assert!(
        matches!(
            events.as_slice(),
            [
                ExecutionEvent::Order(OrderEventAny::Filled(_)),
                ExecutionEvent::Order(OrderEventAny::Canceled(_)),
            ]
        ),
        "expected Filled then Canceled, was {events:?}"
    );

    apply_engine_fills(&state, &emitter, cid, &[("trade-link-stream", "0.0004")]);

    let events = drain_events(&mut rx);
    assert!(events.is_empty(), "expected no events, was {events:?}");
    assert!(state.real_filled_qty(&cid).is_none());
}

/// A fill the engine applies for an order dispatch does not track emits and records nothing.
#[rstest]
fn test_futures_applied_fill_for_an_untracked_order_emits_nothing() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let cid = ClientOrderId::new("uuid-untracked-applied");

    apply_engine_fills(&state, &emitter, cid, &[("trade-recon", "0.0004")]);

    let events = drain_events(&mut rx);
    assert!(events.is_empty(), "expected no events, was {events:?}");
    assert!(state.real_filled_qty(&cid).is_none());
}

/// A delta echoing no client order id for a venue order an earlier frame linked to a client order
/// id this client did not then track leaves alone a tracked order that reuses the id, whether or
/// not the tracked order's own echoing frame has linked its venue order id, and is reported by its
/// venue order id with no client order id.
#[rstest]
fn test_futures_delta_without_an_echo_for_a_stale_link_skips_a_tracked_order_reusing_its_id(
    #[values(true, false)] is_cancel: bool,
    #[values(true, false)] tracked_placed: bool,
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
    dispatch_delta(&external, &state, &emitter, &instruments, &venue_client_map);
    assert!(matches!(
        drain_events(&mut rx).as_slice(),
        [ExecutionEvent::Report(ExecutionReport::Order(_))]
    ));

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

    let delta = if is_cancel {
        make_open_orders_delta(
            true,
            Some("cancelled_by_user"),
            dec!(0.0006),
            dec!(0.0004),
            None,
            "v-external",
        )
    } else {
        make_open_orders_delta(
            false,
            Some("edited_by_user"),
            dec!(0.0008),
            Decimal::ZERO,
            None,
            "v-external",
        )
    };

    assert_eq!(
        dispatch_delta(&delta, &state, &emitter, &instruments, &venue_client_map),
        None
    );
    let events = drain_events(&mut rx);
    let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
        panic!("expected an order status report, was {events:?}");
    };
    assert_eq!(report.client_order_id, None);
    assert_eq!(report.venue_order_id, VenueOrderId::from("v-external"));
    assert!(state.lookup_identity(&cid).is_some());
    assert!(state.pending_removal(&cid).is_none());
}

/// A removal parks a tracked order's cancellation and names the order for recovery only the first
/// time: a repeat while the cancellation is parked names none.
#[rstest]
fn test_futures_parked_removal_names_its_order_once() {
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
        "uuid-link-signal",
        "v-link-signal",
        dec!(0.001),
    );
    let removal = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0006),
        dec!(0.0004),
        None,
        "v-link-signal",
    );

    assert_eq!(
        dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map),
        Some(cid)
    );
    assert_eq!(
        dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map),
        None
    );
    assert!(drain_events(&mut rx).is_empty());
    assert!(state.pending_removal(&cid).is_some());
}

fn recovered_fill_report(venue_order_id: &str, trade_id: &str, qty: &str) -> FillReport {
    FillReport::new(
        account_id(),
        InstrumentId::from(FUTURES_INSTRUMENT_ID),
        VenueOrderId::new(venue_order_id),
        TradeId::new(trade_id),
        OrderSide::Buy,
        Quantity::from(qty),
        Price::from("70000.0"),
        Money::new(0.0, Currency::USD()),
        LiquiditySide::Maker,
        None,
        None,
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    )
}

/// Fills a venue lookup recovers for an order whose cancellation is parked reach the engine as the
/// order's fills, skipping a fill of another venue order and a fill the stream already sent; the
/// order closes once they cover the cancellation, and otherwise the cancellation stays parked.
#[rstest]
#[case::covering("0.0003", true)]
#[case::short("0.0002", false)]
fn test_futures_recovered_fills_reach_the_engine_ahead_of_a_parked_removal(
    #[case] recovered_qty: &str,
    #[case] covers: bool,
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
        "uuid-link-recover",
        "v-link-recover",
        dec!(0.001),
    );
    let fills = make_fills_delta_with_qty(None, "v-link-recover", "trade-recover-1", dec!(0.0001));
    dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
    let removal = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0006),
        dec!(0.0004),
        None,
        "v-link-recover",
    );
    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);
    assert!(matches!(
        drain_events(&mut rx).as_slice(),
        [ExecutionEvent::Order(OrderEventAny::Filled(_))]
    ));

    dispatch::futures::recovered_fills(
        cid,
        &[
            recovered_fill_report("v-other", "trade-other", "0.0003"),
            recovered_fill_report("v-link-recover", "trade-recover-1", "0.0001"),
            recovered_fill_report("v-link-recover", "trade-recover-2", recovered_qty),
        ],
        &state,
        &emitter,
        &instruments,
        account_id(),
        UnixNanos::default(),
    );

    let events = drain_events(&mut rx);
    let (filled, canceled) = match events.as_slice() {
        [
            ExecutionEvent::Order(OrderEventAny::Filled(filled)),
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled)),
        ] => (filled, Some(canceled)),
        [ExecutionEvent::Order(OrderEventAny::Filled(filled))] => (filled, None),
        _ => panic!("expected the recovered Filled, was {events:?}"),
    };
    assert_eq!(filled.client_order_id, cid);
    assert_eq!(filled.trade_id, TradeId::new("trade-recover-2"));
    assert_eq!(filled.last_qty, Quantity::from(recovered_qty));
    assert_eq!(canceled.is_some(), covers);
    assert_eq!(state.pending_removal(&cid).is_some(), !covers);
}

/// A parked cancellation whose fill recovery is exhausted reaches the engine as the removal delta's
/// canceled status report naming the order, with the venue's cumulative filled quantity, the
/// order's limit price and the removal's reason, and the order leaves dispatch; a release after
/// the cancellation left sends nothing.
#[rstest]
fn test_futures_unrecovered_removal_is_released_to_reconciliation() {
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
        "uuid-link-exhausted",
        "v-link-exhausted",
        dec!(0.001),
    );
    let removal = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0006),
        dec!(0.0004),
        None,
        "v-link-exhausted",
    );
    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);
    assert!(drain_events(&mut rx).is_empty());

    dispatch::futures::release_unrecovered_removal(cid, &state, &emitter, UnixNanos::default());

    let events = drain_events(&mut rx);
    let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
        panic!("expected an order status report, was {events:?}");
    };
    assert_eq!(report.client_order_id, Some(cid));
    assert_eq!(
        report.venue_order_id,
        VenueOrderId::from("v-link-exhausted")
    );
    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.order_side, Some(OrderSide::Buy));
    assert_eq!(report.quantity, Quantity::from("0.001"));
    assert_eq!(report.filled_qty, Quantity::from("0.0004"));
    assert_eq!(report.cancel_reason.as_deref(), Some("cancelled_by_user"));
    assert_eq!(
        report.price.map(|price| price.as_decimal()),
        Some(dec!(70000))
    );
    assert!(state.lookup_identity(&cid).is_none());
    assert!(state.pending_removal(&cid).is_none());

    dispatch::futures::release_unrecovered_removal(cid, &state, &emitter, UnixNanos::default());
    let events = drain_events(&mut rx);
    assert!(events.is_empty(), "expected no events, was {events:?}");
}

/// A cancel-only frame or a fill echoing no client order id, for a venue order an earlier frame
/// linked to a client order id this client did not then track, leaves alone a tracked order that
/// reuses the id and its parked cancellation, and is reported by its venue order id with no client
/// order id.
#[rstest]
fn test_futures_cancel_or_fill_without_an_echo_for_a_stale_link_skips_a_tracked_order(
    #[values(true, false)] is_fill: bool,
) {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::new());
    let instruments = instruments_with(make_futures_perpetual());
    let venue_client_map = empty_string_map();
    let order_instrument_map = empty_instrument_id_map();
    let venue_order_qty = empty_quantity_map();
    let external = make_open_orders_delta(
        false,
        Some("new_placed_order_by_user"),
        dec!(0.001),
        Decimal::ZERO,
        Some("uuid-reused"),
        "v-external",
    );
    dispatch::futures::open_orders_delta(
        &external,
        &state,
        &emitter,
        &instruments,
        &empty_string_map(),
        &order_instrument_map,
        &venue_client_map,
        &venue_order_qty,
        account_id(),
        UnixNanos::default(),
    );
    assert!(matches!(
        drain_events(&mut rx).as_slice(),
        [ExecutionEvent::Report(ExecutionReport::Order(_))]
    ));
    let cid = place_linked_tracked_order(
        &state,
        &emitter,
        &mut rx,
        &instruments,
        &venue_client_map,
        "uuid-reused",
        "v-local",
        dec!(0.002),
    );
    let removal = make_open_orders_delta(
        true,
        Some("cancelled_by_user"),
        dec!(0.0016),
        dec!(0.0004),
        Some("uuid-reused"),
        "v-local",
    );
    dispatch_delta(&removal, &state, &emitter, &instruments, &venue_client_map);
    assert!(state.pending_removal(&cid).is_some());

    if is_fill {
        let fills = make_fills_delta_with_qty(None, "v-external", "trade-external", dec!(0.0004));
        dispatch_fills(&fills, &state, &emitter, &instruments, &venue_client_map);
    } else {
        let cancel = make_open_orders_cancel(Some("cancelled_by_user"), None, "v-external");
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
    }

    let events = drain_events(&mut rx);
    match events.as_slice() {
        [ExecutionEvent::Report(ExecutionReport::Fill(report))] if is_fill => {
            assert_eq!(report.client_order_id, None);
            assert_eq!(report.venue_order_id, VenueOrderId::from("v-external"));
        }
        [ExecutionEvent::Report(ExecutionReport::Order(report))] if !is_fill => {
            assert_eq!(report.client_order_id, None);
            assert_eq!(report.venue_order_id, VenueOrderId::from("v-external"));
        }
        _ => panic!("expected a report of the external order, was {events:?}"),
    }
    assert!(state.lookup_identity(&cid).is_some());
    assert!(state.pending_removal(&cid).is_some());
    assert!(state.real_filled_qty(&cid).is_none());
}
