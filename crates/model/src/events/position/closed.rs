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

use nautilus_core::{
    UUID4,
    nanos::{DurationNanos, UnixNanos},
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{
    data::InstrumentClose,
    enums::{OrderSide, PositionSide},
    events::OrderFilled,
    identifiers::{AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TraderId},
    position::Position,
    types::{Currency, Money, Price, Quantity},
};

/// Represents an event where a position has been closed.
#[repr(C)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct PositionClosed {
    /// The trader ID associated with the event.
    pub trader_id: TraderId,
    /// The strategy ID associated with the event.
    pub strategy_id: StrategyId,
    /// The instrument ID associated with the event.
    pub instrument_id: InstrumentId,
    /// The position ID associated with the event.
    pub position_id: PositionId,
    /// The account ID associated with the position.
    pub account_id: AccountId,
    /// The client order ID for the order which opened the position.
    pub opening_order_id: ClientOrderId,
    /// The client order ID for the order which closed the position.
    pub closing_order_id: Option<ClientOrderId>,
    /// The position entry order side.
    pub entry: OrderSide,
    /// The position side.
    pub side: PositionSide,
    /// The current signed quantity (positive for position side `LONG`, negative for `SHORT`).
    pub signed_qty: Decimal,
    /// The current open quantity.
    pub quantity: Quantity,
    /// The peak directional quantity reached by the position.
    pub peak_quantity: Quantity,
    /// The last fill quantity for the position.
    pub last_qty: Quantity,
    /// The last fill price for the position.
    pub last_px: Price,
    /// The position quote currency.
    pub currency: Currency,
    /// The average open price.
    pub avg_px_open: Decimal,
    /// The average closing price.
    pub avg_px_close: Option<Decimal>,
    /// The realized return for the position.
    pub realized_return: f64,
    /// The realized PnL for the position (including commissions).
    pub realized_pnl: Option<Money>,
    /// The unrealized PnL for the position, set to zero on close.
    pub unrealized_pnl: Money,
    /// The total open duration (nanoseconds).
    pub duration: DurationNanos,
    /// The unique identifier for the event.
    pub event_id: UUID4,
    /// UNIX timestamp (nanoseconds) when the position was opened.
    pub ts_opened: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the position was closed.
    pub ts_closed: Option<UnixNanos>,
    /// UNIX timestamp (nanoseconds) when the event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the event was initialized.
    pub ts_init: UnixNanos,
}

impl PositionClosed {
    #[must_use]
    pub fn create(
        position: &Position,
        fill: &OrderFilled,
        event_id: UUID4,
        ts_init: UnixNanos,
    ) -> Self {
        Self::from_position(
            position,
            position.closing_order_id,
            fill.last_qty,
            fill.last_px,
            event_id,
            fill.ts_event,
            ts_init,
        )
    }

    #[must_use]
    pub fn create_from_instrument_close(
        position: &Position,
        close: &InstrumentClose,
        last_qty: Quantity,
        event_id: UUID4,
        ts_init: UnixNanos,
    ) -> Self {
        Self::from_position(
            position,
            None,
            last_qty,
            close.close_price,
            event_id,
            close.ts_event,
            ts_init,
        )
    }

    fn from_position(
        position: &Position,
        closing_order_id: Option<ClientOrderId>,
        last_qty: Quantity,
        last_px: Price,
        event_id: UUID4,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> Self {
        Self {
            trader_id: position.trader_id,
            strategy_id: position.strategy_id,
            instrument_id: position.instrument_id,
            position_id: position.id,
            account_id: position.account_id,
            opening_order_id: position.opening_order_id,
            closing_order_id,
            entry: position.entry,
            side: position.side,
            signed_qty: position.signed_qty,
            quantity: position.quantity,
            peak_quantity: position.peak_qty,
            last_qty,
            last_px,
            currency: position.quote_currency,
            avg_px_open: position.avg_px_open,
            avg_px_close: position.avg_px_close,
            realized_return: position.realized_return,
            realized_pnl: position.realized_pnl,
            unrealized_pnl: Money::zero(position.quote_currency),
            duration: position.duration_ns,
            event_id,
            ts_opened: position.ts_opened,
            ts_closed: position.ts_closed,
            ts_event,
            ts_init,
        }
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use rstest::*;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        enums::{InstrumentCloseType, OrderSide, PositionSide},
        events::{OrderFilled, order::spec::OrderFilledSpec},
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, TraderId,
            VenueOrderId,
        },
        instruments::{InstrumentAny, stubs::audusd_sim},
        position::Position,
        types::{Currency, Money, Price, Quantity},
    };

    fn create_test_position_closed() -> PositionClosed {
        PositionClosed {
            trader_id: TraderId::from("TRADER-001"),
            strategy_id: StrategyId::from("EMA-CROSS"),
            instrument_id: InstrumentId::from("EURUSD.SIM"),
            position_id: PositionId::from("P-001"),
            account_id: AccountId::from("SIM-001"),
            opening_order_id: ClientOrderId::from("O-19700101-000000-001-001-1"),
            closing_order_id: Some(ClientOrderId::from("O-19700101-000000-001-001-2")),
            entry: OrderSide::Buy,
            side: PositionSide::Flat,
            signed_qty: dec!(0.0),
            quantity: Quantity::from("0"),
            peak_quantity: Quantity::from("150"),
            last_qty: Quantity::from("150"),
            last_px: Price::from("1.0600"),
            currency: Currency::USD(),
            avg_px_open: dec!(1.0525),
            avg_px_close: Some(dec!(1.0600)),
            realized_return: 0.0071,
            realized_pnl: Some(Money::new(112.50, Currency::USD())),
            unrealized_pnl: Money::new(0.0, Currency::USD()),
            duration: DurationNanos::from_hours(1),
            event_id: UUID4::default(),
            ts_opened: UnixNanos::from(1_000_000_000),
            ts_closed: Some(UnixNanos::from(4_600_000_000)),
            ts_event: UnixNanos::from(4_600_000_000),
            ts_init: UnixNanos::from(5_000_000_000),
        }
    }

    fn create_test_order_filled() -> OrderFilled {
        OrderFilledSpec::builder()
            .strategy_id(StrategyId::from("EMA-CROSS"))
            .instrument_id(InstrumentId::from("EURUSD.SIM"))
            .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
            .venue_order_id(VenueOrderId::from("2"))
            .trade_id(TradeId::from("T-002"))
            .order_side(OrderSide::Sell)
            .last_qty(Quantity::from("150"))
            .last_px(Price::from("1.0600"))
            .ts_event(UnixNanos::from(4_600_000_000))
            .ts_init(UnixNanos::from(5_000_000_000))
            .position_id(PositionId::from("P-001"))
            .commission(Money::new(2.5, Currency::USD()))
            .build()
    }

    #[rstest]
    fn test_position_closed_create() {
        let instrument = audusd_sim();
        let initial_fill = OrderFilledSpec::builder()
            .strategy_id(StrategyId::from("EMA-CROSS"))
            .instrument_id(InstrumentId::from("AUD/USD.SIM"))
            .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
            .venue_order_id(VenueOrderId::from("1"))
            .trade_id(TradeId::from("T-001"))
            .last_qty(Quantity::from("100"))
            .last_px(Price::from("0.8000"))
            .ts_event(UnixNanos::from(1_000_000_000))
            .ts_init(UnixNanos::from(2_000_000_000))
            .position_id(PositionId::from("P-001"))
            .commission(Money::new(2.0, Currency::USD()))
            .build();

        let position = Position::new(&InstrumentAny::CurrencyPair(instrument), initial_fill);
        let closing_fill = create_test_order_filled();
        let event_id = UUID4::default();
        let ts_init = UnixNanos::from(6_000_000_000);

        let position_closed = PositionClosed::create(&position, &closing_fill, event_id, ts_init);

        assert_eq!(position_closed.trader_id, position.trader_id);
        assert_eq!(position_closed.strategy_id, position.strategy_id);
        assert_eq!(position_closed.instrument_id, position.instrument_id);
        assert_eq!(position_closed.position_id, position.id);
        assert_eq!(position_closed.account_id, position.account_id);
        assert_eq!(position_closed.opening_order_id, position.opening_order_id);
        assert_eq!(position_closed.closing_order_id, position.closing_order_id);
        assert_eq!(position_closed.entry, position.entry);
        assert_eq!(position_closed.side, position.side);
        assert_eq!(position_closed.signed_qty, position.signed_qty);
        assert_eq!(position_closed.quantity, position.quantity);
        assert_eq!(position_closed.peak_quantity, position.peak_qty);
        assert_eq!(position_closed.last_qty, closing_fill.last_qty);
        assert_eq!(position_closed.last_px, closing_fill.last_px);
        assert_eq!(position_closed.currency, position.quote_currency);
        assert_eq!(position_closed.avg_px_open, position.avg_px_open);
        assert_eq!(position_closed.avg_px_close, position.avg_px_close);
        assert_eq!(position_closed.realized_return, position.realized_return);
        assert_eq!(position_closed.realized_pnl, position.realized_pnl);
        assert_eq!(
            position_closed.unrealized_pnl,
            Money::new(0.0, position.quote_currency)
        );
        assert_eq!(position_closed.duration, position.duration_ns);
        assert_eq!(position_closed.event_id, event_id);
        assert_eq!(position_closed.ts_opened, position.ts_opened);
        assert_eq!(position_closed.ts_closed, position.ts_closed);
        assert_eq!(position_closed.ts_event, closing_fill.ts_event);
        assert_eq!(position_closed.ts_init, ts_init);
    }

    #[rstest]
    fn test_position_closed_create_from_instrument_close() {
        let instrument = audusd_sim();
        let opening_fill = OrderFilledSpec::builder()
            .strategy_id(StrategyId::from("EMA-CROSS"))
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
            .trade_id(TradeId::from("T-001"))
            .last_qty(Quantity::from("100"))
            .last_px(Price::from("0.80000"))
            .ts_event(UnixNanos::from(1_000_000_000))
            .ts_init(UnixNanos::from(2_000_000_000))
            .position_id(PositionId::from("P-001"))
            .commission(Money::new(2.0, Currency::USD()))
            .build();
        let closing_fill = OrderFilledSpec::builder()
            .strategy_id(StrategyId::from("EMA-CROSS"))
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
            .trade_id(TradeId::from("T-002"))
            .order_side(OrderSide::Sell)
            .last_qty(Quantity::from("100"))
            .last_px(Price::from("0.90000"))
            .ts_event(UnixNanos::from(4_000_000_000))
            .ts_init(UnixNanos::from(5_000_000_000))
            .position_id(PositionId::from("P-001"))
            .commission(Money::new(2.5, Currency::USD()))
            .build();
        let mut position = Position::new(&InstrumentAny::CurrencyPair(instrument), opening_fill);
        position.apply(&closing_fill);

        let close = InstrumentClose::new(
            position.instrument_id,
            Price::from("0.95000"),
            InstrumentCloseType::ContractExpired,
            UnixNanos::from(6_000_000_000),
            UnixNanos::from(7_000_000_000),
        );

        let event_id = UUID4::default();

        let position_closed = PositionClosed::create_from_instrument_close(
            &position,
            &close,
            Quantity::from("70"),
            event_id,
            UnixNanos::from(8_000_000_000),
        );

        assert_eq!(
            position.closing_order_id,
            Some(ClientOrderId::from("O-19700101-000000-001-001-2"))
        );
        assert_eq!(
            position_closed,
            PositionClosed {
                trader_id: position.trader_id,
                strategy_id: StrategyId::from("EMA-CROSS"),
                instrument_id: InstrumentId::from("AUD/USD.SIM"),
                position_id: PositionId::from("P-001"),
                account_id: position.account_id,
                opening_order_id: ClientOrderId::from("O-19700101-000000-001-001-1"),
                closing_order_id: None,
                entry: OrderSide::Buy,
                side: PositionSide::Flat,
                signed_qty: dec!(0),
                quantity: Quantity::from("0"),
                peak_quantity: Quantity::from("100"),
                last_qty: Quantity::from("70"),
                last_px: Price::from("0.95000"),
                currency: Currency::USD(),
                avg_px_open: dec!(0.8),
                avg_px_close: Some(dec!(0.9)),
                realized_return: position.realized_return,
                realized_pnl: Some(Money::from("5.50 USD")),
                unrealized_pnl: Money::zero(Currency::USD()),
                duration: DurationNanos::from_secs(3),
                event_id,
                ts_opened: UnixNanos::from(1_000_000_000),
                ts_closed: Some(UnixNanos::from(4_000_000_000)),
                ts_event: UnixNanos::from(6_000_000_000),
                ts_init: UnixNanos::from(8_000_000_000),
            }
        );
    }

    #[rstest]
    fn test_position_closed_flat_position() {
        let position_closed = create_test_position_closed();

        assert_eq!(position_closed.side, PositionSide::Flat);
        assert_eq!(position_closed.signed_qty, dec!(0.0));
        assert_eq!(position_closed.quantity, Quantity::from("0"));
        assert_eq!(
            position_closed.unrealized_pnl,
            Money::new(0.0, Currency::USD())
        );
    }

    #[rstest]
    fn test_position_closed_loss_scenario() {
        let mut position_closed = create_test_position_closed();
        position_closed.avg_px_close = Some(dec!(1.0400)); // Sold below open price
        position_closed.realized_return = -0.0119;
        position_closed.realized_pnl = Some(Money::new(-187.50, Currency::USD()));

        assert_eq!(position_closed.avg_px_close, Some(dec!(1.0400)));
        assert!(position_closed.realized_return < 0.0);
        assert_eq!(
            position_closed.realized_pnl,
            Some(Money::new(-187.50, Currency::USD()))
        );
    }
}
