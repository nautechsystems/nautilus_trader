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

use super::*;

#[rstest]
fn test_create_inferred_reconciliation_trade_id_differs_across_instruments() {
    let first = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );
    let second = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("EUR/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_inferred_reconciliation_trade_ids_returns_only_verified_reconciliation_fills(
    instrument: InstrumentAny,
) {
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-INFERRED-FILLS");
    let position_id = PositionId::new(format!("{}-EXTERNAL", instrument.id()));
    let first_qty = Quantity::from(40);
    let second_qty = Quantity::from(60);
    let cumulative_qty = Quantity::from(100);
    let first_id = create_inferred_reconciliation_trade_id(
        account_id,
        instrument.id(),
        ClientOrderId::from("O-INFERRED-FILLS"),
        Some(venue_order_id),
        OrderSide::Buy,
        OrderType::Limit,
        first_qty,
        first_qty,
        Price::from("1.00000"),
        position_id,
        UnixNanos::from(1_000),
    );
    let second_id = create_inferred_reconciliation_trade_id(
        account_id,
        instrument.id(),
        ClientOrderId::from("O-INFERRED-FILLS"),
        Some(venue_order_id),
        OrderSide::Buy,
        OrderType::Limit,
        cumulative_qty,
        second_qty,
        Price::from("1.00000"),
        position_id,
        UnixNanos::from(2_000),
    );
    let decoy_id = TradeId::from("2d89666b-1a1e-5a75-b193-4eb3b454c757");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-INFERRED-FILLS"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(200))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    for (trade_id, last_qty, ts_event, reconciliation) in [
        (first_id, first_qty, 1_000, true),
        (second_id, second_qty, 2_000, true),
        (decoy_id, Quantity::from(20), 3_000, false),
    ] {
        let fill = OrderFilledSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(venue_order_id)
            .account_id(account_id)
            .trade_id(trade_id)
            .order_side(OrderSide::Buy)
            .order_type(OrderType::Limit)
            .last_qty(last_qty)
            .last_px(Price::from("1.00000"))
            .currency(instrument.quote_currency())
            .position_id(position_id)
            .ts_event(UnixNanos::from(ts_event))
            .ts_init(UnixNanos::from(ts_event))
            .reconciliation(reconciliation)
            .build();
        order
            .apply(OrderEventAny::Filled(fill))
            .expect("test fill must apply");
    }

    let events = order.events().into_iter().cloned().collect();

    let replayed = OrderAny::from_events(events).expect("order replay must succeed");
    let inferred_ids = inferred_reconciliation_trade_ids(&replayed).unwrap();

    assert!(is_inferred_reconciliation_trade_id_format(&decoy_id));
    assert_eq!(replayed.filled_qty(), Quantity::from(120));
    assert_eq!(inferred_ids, vec![first_id, second_id]);
}

#[rstest]
#[case::venue_trade_id("T-000001")]
#[case::uuid_v4("2d89666b-1a1e-4a75-b193-4eb3b454c757")]
fn test_is_inferred_reconciliation_trade_id_format_rejects_other_formats(#[case] value: &str) {
    let trade_id = TradeId::from(value);

    assert!(!is_inferred_reconciliation_trade_id_format(&trade_id));
}

#[rstest]
fn test_create_inferred_reconciliation_trade_id_is_deterministic() {
    let first = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );
    let second = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );

    assert_eq!(first, second);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_is_deterministic() {
    let first = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );
    let second = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );

    assert_eq!(first, second);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_differs_across_instruments() {
    let first = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );
    let second = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("EUR/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_differs_across_accounts() {
    let first = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );
    let second = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-002"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_differs_across_ts_last() {
    let first = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1_000_000),
    );
    let second = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(2_000_000),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_create_inferred_reconciliation_trade_id_differs_across_accounts() {
    let first = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );
    let second = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-002"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_create_inferred_reconciliation_trade_id_differs_across_ts_last() {
    let first = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1_000_000),
    );
    let second = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(2_000_000),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_differs_across_tags() {
    let close = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Sell,
        OrderType::Market,
        Quantity::from("100000"),
        Some(Price::from("1.00000")),
        None,
        Some("CLOSE"),
        UnixNanos::from(1),
    );
    let open = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Sell,
        OrderType::Market,
        Quantity::from("100000"),
        Some(Price::from("1.00000")),
        None,
        Some("OPEN"),
        UnixNanos::from(1),
    );

    assert_ne!(close, open);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_varies_with_each_field() {
    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let position_id = PositionId::from("P-1");
    let price = Price::from("1.00010");

    let baseline = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        instrument_id,
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(price),
        Some(position_id),
        Some("CLOSE"),
        UnixNanos::from(1),
    );

    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Sell,
            OrderType::Limit,
            Quantity::from("100000"),
            Some(price),
            Some(position_id),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "side must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Market,
            Quantity::from("100000"),
            Some(price),
            Some(position_id),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "order type must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("50000"),
            Some(price),
            Some(position_id),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "quantity must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("100000"),
            Some(Price::from("1.00020")),
            Some(position_id),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "price must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("100000"),
            None,
            Some(position_id),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "Some(price) vs None must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("100000"),
            Some(price),
            Some(PositionId::from("P-2")),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "venue position id must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("100000"),
            Some(price),
            None,
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "Some(position) vs None must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("100000"),
            Some(price),
            Some(position_id),
            None,
            UnixNanos::from(1),
        ),
        "Some(tag) vs None must discriminate",
    );
}

#[rstest]
fn test_create_inferred_reconciliation_trade_id_varies_with_each_field() {
    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let client_order_id = ClientOrderId::from("O-1");
    let venue_order_id = VenueOrderId::from("V-1");
    let position_id = PositionId::from("AUD/USD.SIM-EXTERNAL");
    let qty = Quantity::from("100000");
    let px = Price::from("1.00000");

    let baseline = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        instrument_id,
        client_order_id,
        Some(venue_order_id),
        OrderSide::Buy,
        OrderType::Limit,
        qty,
        qty,
        px,
        position_id,
        UnixNanos::from(1),
    );

    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            ClientOrderId::from("O-2"),
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "client order id must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from("V-2")),
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "venue order id must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            None,
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "Some(venue order id) vs None must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Sell,
            OrderType::Limit,
            qty,
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "order side must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Market,
            qty,
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "order type must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("50000"),
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "filled qty must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            Quantity::from("50000"),
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "last qty must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            qty,
            Price::from("1.00010"),
            position_id,
            UnixNanos::from(1),
        ),
        "last px must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            qty,
            px,
            PositionId::from("P-OTHER"),
            UnixNanos::from(1),
        ),
        "position id must discriminate",
    );
}

#[rstest]
fn test_position_reconciliation_venue_order_id_parses_as_uuid_v5() {
    let id = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );

    let uuid = Uuid::parse_str(id.as_str()).expect("id must be a valid uuid");
    assert_eq!(uuid.get_version_num(), 5, "uuid version nibble must be 5");
}

#[rstest]
fn test_inferred_reconciliation_trade_id_parses_as_uuid_v5() {
    let id = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );

    let uuid = Uuid::parse_str(id.as_str()).expect("id must be a valid uuid");
    assert_eq!(uuid.get_version_num(), 5, "uuid version nibble must be 5");
}
