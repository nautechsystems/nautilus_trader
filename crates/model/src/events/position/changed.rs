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

use nautilus_core::{UUID4, UnixNanos};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{
    enums::{OrderSide, PositionSide},
    events::OrderFilled,
    identifiers::{AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TraderId},
    position::Position,
    types::{Currency, Money, Price, Quantity},
};

/// Represents an event where a position has changed.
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
pub struct PositionChanged {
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
    /// The average close price.
    pub avg_px_close: Option<Decimal>,
    /// The realized return for the position.
    pub realized_return: f64,
    /// The realized PnL for the position (including commissions).
    pub realized_pnl: Option<Money>,
    /// The unrealized PnL for the position (including commissions).
    pub unrealized_pnl: Money,
    /// The unique identifier for the event.
    pub event_id: UUID4,
    /// UNIX timestamp (nanoseconds) when the position was opened.
    pub ts_opened: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the event was initialized.
    pub ts_init: UnixNanos,
}

impl PositionChanged {
    #[must_use]
    pub fn create(
        position: &Position,
        fill: &OrderFilled,
        event_id: UUID4,
        ts_init: UnixNanos,
    ) -> Self {
        let unrealized_pnl = position.unrealized_pnl(fill.last_px).unwrap_or_else(|e| {
            log::error!(
                "Failed to calculate unrealized PnL for position {}: {e}",
                position.id
            );
            Money::zero(position.settlement_currency)
        });

        Self {
            trader_id: position.trader_id,
            strategy_id: position.strategy_id,
            instrument_id: position.instrument_id,
            position_id: position.id,
            account_id: position.account_id,
            opening_order_id: position.opening_order_id,
            entry: position.entry,
            side: position.side,
            signed_qty: position.signed_qty,
            quantity: position.quantity,
            peak_quantity: position.peak_qty,
            last_qty: fill.last_qty,
            last_px: fill.last_px,
            currency: position.quote_currency,
            avg_px_open: position.avg_px_open,
            avg_px_close: position.avg_px_close,
            realized_return: position.realized_return,
            realized_pnl: position.realized_pnl,
            unrealized_pnl,
            event_id,
            ts_opened: position.ts_opened,
            ts_event: fill.ts_event,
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
        enums::{OrderSide, PositionSide},
        events::{OrderFilled, order::spec::OrderFilledSpec},
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, TraderId,
            VenueOrderId,
        },
        instruments::{
            Instrument, InstrumentAny,
            stubs::{audusd_sim, btcusd_bybit},
        },
        position::Position,
        types::{Currency, Money, Price, Quantity},
    };

    fn create_test_position_changed() -> PositionChanged {
        PositionChanged {
            trader_id: TraderId::from("TRADER-001"),
            strategy_id: StrategyId::from("EMA-CROSS"),
            instrument_id: InstrumentId::from("EURUSD.SIM"),
            position_id: PositionId::from("P-001"),
            account_id: AccountId::from("SIM-001"),
            opening_order_id: ClientOrderId::from("O-19700101-000000-001-001-1"),
            entry: OrderSide::Buy,
            side: PositionSide::Long,
            signed_qty: dec!(150.0),
            quantity: Quantity::from("150"),
            peak_quantity: Quantity::from("150"),
            last_qty: Quantity::from("50"),
            last_px: Price::from("1.0550"),
            currency: Currency::USD(),
            avg_px_open: dec!(1.0525),
            avg_px_close: None,
            realized_return: 0.0,
            realized_pnl: None,
            unrealized_pnl: Money::new(75.0, Currency::USD()),
            event_id: UUID4::default(),
            ts_opened: UnixNanos::from(1_000_000_000),
            ts_event: UnixNanos::from(1_500_000_000),
            ts_init: UnixNanos::from(2_500_000_000),
        }
    }

    fn create_test_order_filled() -> OrderFilled {
        OrderFilledSpec::builder()
            .strategy_id(StrategyId::from("EMA-CROSS"))
            .instrument_id(InstrumentId::from("AUD/USD.SIM"))
            .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
            .venue_order_id(VenueOrderId::from("2"))
            .trade_id(TradeId::from("T-002"))
            .last_qty(Quantity::from("50"))
            .last_px(Price::from("0.8050"))
            .ts_event(UnixNanos::from(1_500_000_000))
            .ts_init(UnixNanos::from(2_500_000_000))
            .position_id(PositionId::from("P-001"))
            .commission(Money::new(1.0, Currency::USD()))
            .build()
    }

    #[rstest]
    fn test_position_changed_create() {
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
        let change_fill = create_test_order_filled();
        let event_id = UUID4::default();
        let ts_init = UnixNanos::from(3_000_000_000);

        let position_changed = PositionChanged::create(&position, &change_fill, event_id, ts_init);

        assert_eq!(position_changed.trader_id, position.trader_id);
        assert_eq!(position_changed.strategy_id, position.strategy_id);
        assert_eq!(position_changed.instrument_id, position.instrument_id);
        assert_eq!(position_changed.position_id, position.id);
        assert_eq!(position_changed.account_id, position.account_id);
        assert_eq!(position_changed.opening_order_id, position.opening_order_id);
        assert_eq!(position_changed.entry, position.entry);
        assert_eq!(position_changed.side, position.side);
        assert_eq!(position_changed.signed_qty, position.signed_qty);
        assert_eq!(position_changed.quantity, position.quantity);
        assert_eq!(position_changed.peak_quantity, position.peak_qty);
        assert_eq!(position_changed.last_qty, change_fill.last_qty);
        assert_eq!(position_changed.last_px, change_fill.last_px);
        assert_eq!(position_changed.currency, position.quote_currency);
        assert_eq!(position_changed.avg_px_open, position.avg_px_open);
        assert_eq!(position_changed.avg_px_close, position.avg_px_close);
        assert_eq!(position_changed.realized_return, position.realized_return);
        assert_eq!(position_changed.realized_pnl, position.realized_pnl);
        assert_eq!(
            position_changed.unrealized_pnl,
            Money::new(0.50, position.quote_currency)
        );
        assert_eq!(position_changed.event_id, event_id);
        assert_eq!(position_changed.ts_opened, position.ts_opened);
        assert_eq!(position_changed.ts_event, change_fill.ts_event);
        assert_eq!(position_changed.ts_init, ts_init);
    }

    #[rstest]
    fn test_position_changed_create_with_applied_fill() {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let opening_fill = OrderFilledSpec::builder()
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-1"))
            .venue_order_id(VenueOrderId::from("V-1"))
            .trade_id(TradeId::from("T-1"))
            .order_side(OrderSide::Buy)
            .last_qty(Quantity::from("100000"))
            .last_px(Price::from("1.00000"))
            .position_id(PositionId::from("P-1"))
            .build();
        let change_fill = OrderFilledSpec::builder()
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-2"))
            .venue_order_id(VenueOrderId::from("V-2"))
            .trade_id(TradeId::from("T-2"))
            .order_side(OrderSide::Buy)
            .last_qty(Quantity::from("100000"))
            .last_px(Price::from("1.00100"))
            .position_id(PositionId::from("P-1"))
            .build();

        let mut position = Position::new(&instrument, opening_fill);
        position.apply(&change_fill);

        let event = PositionChanged::create(
            &position,
            &change_fill,
            UUID4::default(),
            UnixNanos::from(2),
        );

        assert_eq!(event.unrealized_pnl, Money::from("100.00 USD"));
        assert_eq!(
            event.unrealized_pnl,
            position.unrealized_pnl(change_fill.last_px).unwrap()
        );
    }

    #[rstest]
    fn test_position_changed_unrealized_pnl_uses_settlement_currency() {
        let instrument = InstrumentAny::CryptoPerpetual(btcusd_bybit());
        let opening_fill = OrderFilledSpec::builder()
            .instrument_id(instrument.id())
            .position_id(PositionId::from("P-001"))
            .order_side(OrderSide::Buy)
            .last_qty(Quantity::from("10000"))
            .last_px(Price::from("10000.0"))
            .currency(Currency::USD())
            .build();
        let change_fill = OrderFilledSpec::builder()
            .instrument_id(instrument.id())
            .position_id(PositionId::from("P-001"))
            .order_side(OrderSide::Buy)
            .last_qty(Quantity::from("10000"))
            .last_px(Price::from("12500.0"))
            .currency(Currency::USD())
            .trade_id(TradeId::from("T-002"))
            .build();
        let mut position = Position::new(&instrument, opening_fill);
        position.apply(&change_fill);

        let event = PositionChanged::create(
            &position,
            &change_fill,
            UUID4::default(),
            UnixNanos::default(),
        );

        assert_eq!(event.currency, Currency::USD());
        assert_eq!(event.unrealized_pnl.currency, Currency::BTC());
        assert_eq!(
            event.unrealized_pnl,
            position.unrealized_pnl(change_fill.last_px).unwrap()
        );
    }

    #[rstest]
    fn test_position_changed_different_sides() {
        let mut long_position = create_test_position_changed();
        long_position.side = PositionSide::Long;
        long_position.signed_qty = dec!(150.0);

        let mut short_position = create_test_position_changed();
        short_position.side = PositionSide::Short;
        short_position.signed_qty = dec!(-150.0);

        assert_eq!(long_position.side, PositionSide::Long);
        assert_eq!(long_position.signed_qty, dec!(150.0));

        assert_eq!(short_position.side, PositionSide::Short);
        assert_eq!(short_position.signed_qty, dec!(-150.0));
    }
}
