# -------------------------------------------------------------------------------------------------
#  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
#  https://nautechsystems.io
#
#  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
#  You may not use this file except in compliance with the License.
#  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
#
#  Unless required by applicable law or agreed to in writing, software
#  distributed under the License is distributed on an "AS IS" BASIS,
#  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
#  See the License for the specific language governing permissions and
#  limitations under the License.
# -------------------------------------------------------------------------------------------------
"""
Test reports behavior.
"""

from decimal import Decimal

import pytest
from tests.providers import TestInstrumentProvider
from tests.unit.model.factories import make_fill_report
from tests.unit.model.factories import make_market_order_snapshot_values
from tests.unit.model.factories import make_order_initialized
from tests.unit.model.factories import make_order_status_report
from tests.unit.model.factories import make_position_fill
from tests.unit.model.factories import make_position_status_report

from nautilus_trader.core import UUID4
from nautilus_trader.model import AccountId
from nautilus_trader.model import AvgPxReconciliation
from nautilus_trader.model import ClientId
from nautilus_trader.model import ClientOrderId
from nautilus_trader.model import ContingencyType
from nautilus_trader.model import ExecAlgorithmId
from nautilus_trader.model import ExecutionMassStatus
from nautilus_trader.model import FillReport
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import Money
from nautilus_trader.model import OrderInitialized
from nautilus_trader.model import OrderListId
from nautilus_trader.model import OrderSide
from nautilus_trader.model import OrderSnapshot
from nautilus_trader.model import OrderStatusReport
from nautilus_trader.model import OrderType
from nautilus_trader.model import PortfolioSnapshot
from nautilus_trader.model import Position
from nautilus_trader.model import PositionAdjusted
from nautilus_trader.model import PositionAdjustmentType
from nautilus_trader.model import PositionChanged
from nautilus_trader.model import PositionClosed
from nautilus_trader.model import PositionId
from nautilus_trader.model import PositionOpened
from nautilus_trader.model import PositionSide
from nautilus_trader.model import PositionSnapshot
from nautilus_trader.model import PositionStatusReport
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import StrategyId
from nautilus_trader.model import TimeInForce
from nautilus_trader.model import TraderId
from nautilus_trader.model import TriggerType
from nautilus_trader.model import Venue
from nautilus_trader.model import VenueOrderId


@pytest.mark.parametrize("avg_px", [Decimal("0.80125000000000001230"), Decimal(0), None])
def test_fill_report_to_dict_and_from_dict_roundtrip(
    audusd_id: InstrumentId,
    avg_px: Decimal | None,
) -> None:
    """
    Test fill report to dict and from dict roundtrip.
    """
    report = make_fill_report(audusd_id, avg_px=avg_px)

    data = report.to_dict()
    restored = FillReport.from_dict(data)

    assert data["type"] == "FillReport"
    assert data["avg_px"] == (str(avg_px) if avg_px is not None else None)
    assert restored == report
    assert restored.avg_px == avg_px
    assert restored.client_order_id == ClientOrderId("O-1")
    assert restored.venue_position_id == PositionId("P-1")


def test_order_status_report_to_dict_and_from_dict_roundtrip(audusd_id: InstrumentId) -> None:
    """
    Test order status report to dict and from dict roundtrip.
    """
    report = make_order_status_report(audusd_id, include_optionals=False)

    data = report.to_dict()
    restored = OrderStatusReport.from_dict(data)
    report_with_optionals = make_order_status_report(audusd_id, include_optionals=True)
    data_with_optionals = report_with_optionals.to_dict()
    restored_with_optionals = OrderStatusReport.from_dict(data_with_optionals)

    assert data["type"] == "OrderStatusReport"
    assert data["avg_px"] is None
    assert restored.avg_px is None
    assert report.is_open
    assert restored.venue_order_id == VenueOrderId("1")
    assert restored.filled_qty == Quantity.from_int(25_000)
    assert report_with_optionals.linked_order_ids == [ClientOrderId("O-2")]
    assert report_with_optionals.avg_px == Decimal("1.00005000000000001230")
    assert data_with_optionals["avg_px"] == "1.00005000000000001230"
    assert restored_with_optionals.avg_px == report_with_optionals.avg_px
    assert restored_with_optionals == report_with_optionals
    assert report_with_optionals.post_only is True
    assert report_with_optionals.trigger_type == TriggerType.BID_ASK


def test_execution_mass_status_adds_reports_and_roundtrips(audusd_id: InstrumentId) -> None:
    """
    Test execution mass status adds reports and roundtrips.
    """
    order_report = make_order_status_report(audusd_id, include_optionals=False)
    fill_report = make_fill_report(audusd_id)
    position_report = make_position_status_report(audusd_id)

    status = ExecutionMassStatus(
        client_id=ClientId("CID"),
        account_id=AccountId("SIM-001"),
        venue=Venue("SIM"),
        ts_init=77,
    )

    status.add_order_reports([order_report])
    status.add_fill_reports([fill_report])
    status.add_position_reports([position_report])

    data = status.to_dict()
    restored = ExecutionMassStatus.from_dict(data)

    assert data["type"] == "ExecutionMassStatus"
    assert data["lookback_start"] is None
    assert data["reports_complete"] is True
    assert status.lookback_start is None
    assert status.reports_complete is True
    assert restored.lookback_start is None
    assert restored.reports_complete is True
    assert list(data["order_reports"].keys()) == ["1"]
    assert list(data["fill_reports"].keys()) == ["1"]
    assert list(data["position_reports"].keys()) == ["AUD/USD.SIM"]
    assert list(restored.order_reports.keys()) == [VenueOrderId("1")]
    assert list(restored.fill_reports.keys()) == [VenueOrderId("1")]
    assert list(restored.position_reports.keys()) == [InstrumentId.from_str("AUD/USD.SIM")]


def test_order_initialized_to_dict_and_from_dict_roundtrip(audusd_id: InstrumentId) -> None:
    """
    Test order initialized to dict and from dict roundtrip.
    """
    event = make_order_initialized(audusd_id)

    restored = OrderInitialized.from_dict(event.to_dict())

    assert restored.trader_id == TraderId("TRADER-001")
    assert restored.strategy_id == StrategyId("S-001")
    assert restored.instrument_id == audusd_id
    assert restored.client_order_id == ClientOrderId("O-1")
    assert restored.order_side == OrderSide.BUY
    assert restored.order_type == OrderType.STOP_LIMIT
    assert restored.quantity == Quantity.from_int(100_000)
    assert restored.time_in_force == TimeInForce.GTC
    assert restored.post_only is True
    assert restored.reduce_only is False
    assert restored.quote_quantity is False
    assert restored.reconciliation is False
    assert restored.event_id == event.event_id
    assert restored.ts_event == 1
    assert restored.ts_init == 2
    assert restored.price == Price.from_str("1.00010")
    assert restored.activation_price is None
    assert restored.trigger_price == Price.from_str("0.99990")
    assert restored.trigger_type == TriggerType.BID_ASK
    assert restored.limit_offset is None
    assert restored.trailing_offset is None
    assert restored.trailing_offset_type is None
    assert restored.expire_time == 3
    assert restored.display_qty == Quantity.from_int(50_000)
    assert restored.emulation_trigger == TriggerType.LAST_PRICE
    assert restored.trigger_instrument_id == audusd_id
    assert restored.contingency_type == ContingencyType.OCO
    assert restored.order_list_id == OrderListId("L-1")
    assert restored.linked_order_ids == [ClientOrderId("O-2")]
    assert restored.parent_order_id == ClientOrderId("O-P")
    assert restored.exec_algorithm_id == ExecAlgorithmId("VWAP")
    assert restored.exec_algorithm_params == {"speed": "fast"}
    assert restored.exec_spawn_id == ClientOrderId("O-X")
    assert restored.tags == ["tag-1", "tag-2"]


def test_order_snapshot_dict_roundtrip(audusd_id: InstrumentId) -> None:
    """
    Test that an order snapshot preserves commissions, timestamps, and optional fields.
    """
    values = make_market_order_snapshot_values(audusd_id)
    values.update(
        commissions=["123456789.12345678 USDT"],
        ts_last=1_700_000_000_000_000_011,
        causation_id="91762096-b188-49ea-8562-8d8a4cc22ff2",
    )

    snapshot = OrderSnapshot.from_dict(values)
    encoded = snapshot.to_dict()

    assert encoded["type"] == "OrderSnapshot"
    assert encoded["commissions"] == ["123456789.12345678 USDT"]
    assert encoded["ts_last"] == 1_700_000_000_000_000_011
    assert encoded["causation_id"] == "91762096-b188-49ea-8562-8d8a4cc22ff2"
    assert encoded["trigger_price"] is None
    assert OrderSnapshot.from_dict(encoded) == snapshot


def test_position_adjusted_to_dict_and_from_dict_roundtrip(audusd_id: InstrumentId) -> None:
    """
    Test position adjusted to dict and from dict roundtrip.
    """
    event = PositionAdjusted(
        trader_id=TraderId("TRADER-001"),
        strategy_id=StrategyId("S-001"),
        instrument_id=audusd_id,
        position_id=PositionId("P-1"),
        account_id=AccountId("SIM-001"),
        adjustment_type=PositionAdjustmentType.FUNDING,
        quantity_change=Decimal("100.5"),
        pnl_change=Money.from_str("12.00 USD"),
        reason="funding",
        event_id=UUID4(),
        ts_event=10,
        ts_init=11,
    )

    restored = PositionAdjusted.from_dict(event.to_dict())

    assert restored.adjustment_type == PositionAdjustmentType.FUNDING
    assert restored.quantity_change == Decimal("100.5")
    assert restored.pnl_change == Money.from_str("12.00 USD")
    assert restored.reason == "funding"


def test_position_status_report_properties_and_roundtrip(audusd_id: InstrumentId) -> None:
    """
    Test position status report properties and roundtrip.
    """
    report = make_position_status_report(audusd_id)
    restored = PositionStatusReport.from_dict(report.to_dict())

    assert report.is_long
    assert not report.is_short
    assert not report.is_flat
    assert report.quantity == Quantity.from_int(100_000)
    assert report.avg_px_open == Decimal("1.00010")
    assert report.avg_px_open_reconciliation == AvgPxReconciliation.MATCH
    assert report.avg_px_open_precision is None
    assert report.liquidation_price is None
    assert restored == report


def test_position_status_report_avg_px_open_metadata_roundtrip(audusd_id: InstrumentId) -> None:
    """
    Test position status report average entry metadata survives a dict roundtrip.
    """
    report = PositionStatusReport(
        account_id=AccountId("SIM-001"),
        instrument_id=audusd_id,
        position_side=PositionSide.LONG,
        quantity=Quantity.from_int(100_000),
        ts_last=10,
        ts_init=20,
        avg_px_open=Decimal("1.00010"),
        avg_px_open_reconciliation=AvgPxReconciliation.OPENING_ONLY,
        avg_px_open_precision=4,
    )

    data = report.to_dict()
    restored = PositionStatusReport.from_dict(data)

    assert data["avg_px_open"] == "1.00010"
    assert data["avg_px_open_reconciliation"] == "OPENING_ONLY"
    assert data["avg_px_open_precision"] == 4
    assert restored == report
    assert restored.avg_px_open_reconciliation == AvgPxReconciliation.OPENING_ONLY
    assert restored.avg_px_open_precision == 4


@pytest.mark.parametrize("liquidation_price", [Decimal("0.87654321987654321"), Decimal(0), None])
def test_position_status_report_liquidation_price_roundtrip(
    audusd_id: InstrumentId,
    liquidation_price: Decimal | None,
) -> None:
    """
    Preserve the optional liquidation price through a dictionary roundtrip.
    """
    report = PositionStatusReport(
        account_id=AccountId("SIM-001"),
        instrument_id=audusd_id,
        position_side=PositionSide.LONG,
        quantity=Quantity.from_int(100_000),
        ts_last=10,
        ts_init=20,
        avg_px_open=Decimal("1.00010"),
        liquidation_price=liquidation_price,
    )

    data = report.to_dict()
    restored = PositionStatusReport.from_dict(data)

    assert report.liquidation_price == liquidation_price
    assert data["liquidation_price"] == (
        str(liquidation_price) if liquidation_price is not None else None
    )
    assert restored == report
    assert restored.liquidation_price == liquidation_price


def test_position_status_report_from_dict_without_liquidation_price(
    audusd_id: InstrumentId,
) -> None:
    """
    Read older reports that omit the liquidation price.
    """
    report = make_position_status_report(audusd_id)
    data = report.to_dict()
    del data["liquidation_price"]

    restored = PositionStatusReport.from_dict(data)

    assert restored == report
    assert restored.liquidation_price is None


def test_position_snapshot_dict_roundtrip() -> None:
    """
    Test that a position snapshot preserves PnL, commissions, and replay state.
    """
    instrument = TestInstrumentProvider.audusd_sim()
    fill = make_position_fill(instrument)
    position = Position(instrument=instrument, fill=fill)
    values = position.to_dict()
    replay_state = {"events": [{"trade_id": "T-REPLAY", "ts_event": 1_700_000_000_000_000_003}]}
    values.update(
        unrealized_pnl=None,
        realized_pnl="-123456789.12345678 USDT",
        commissions=["2.87654321 USDT"],
        ts_last=1_700_000_000_000_000_019,
        replay_state=replay_state,
    )

    snapshot = PositionSnapshot.from_dict(values)
    encoded = snapshot.to_dict()

    assert encoded["type"] == "PositionSnapshot"
    assert encoded["unrealized_pnl"] is None
    assert encoded["realized_pnl"] == "-123456789.12345678 USDT"
    assert encoded["commissions"] == ["2.87654321 USDT"]
    assert encoded["ts_last"] == 1_700_000_000_000_000_019
    assert encoded["replay_state"] == replay_state
    assert PositionSnapshot.from_dict(encoded) == snapshot


def test_portfolio_snapshot_dict_roundtrip() -> None:
    """
    Test that a portfolio snapshot preserves balances, valuations, and metadata.
    """
    values = {
        "type": "PortfolioSnapshot",
        "account_id": "SIM-001",
        "account_type": "MARGIN",
        "base_currency": "USD",
        "balances": [
            {
                "currency": "USDT",
                "total": "123456789.12345678 USDT",
                "locked": "1.24691357 USDT",
                "free": "123456787.87654321 USDT",
            },
        ],
        "margins": [
            {
                "initial": "12.34567891 USDT",
                "maintenance": "6.78912345 USDT",
                "currency": "USDT",
                "instrument_id": "BTCUSDT.SIM",
            },
        ],
        "unrealized_pnls": ["12.34567891 USDT"],
        "realized_pnls": ["-23.45678912 USDT"],
        "total_equity": ["123456801.46913569 USDT"],
        "base_currency_equity": "123456800.40 USD",
        "is_stale": True,
        "stale_instruments": ["BTCUSDT.SIM"],
        "stale_currencies": ["USDT"],
        "unpriced_instruments": ["ETHUSDT.SIM"],
        "is_registration": True,
        "event_id": "91762096-b188-49ea-8562-8d8a4cc22ff2",
        "ts_event": 1_700_000_000_000_000_007,
        "ts_init": 1_700_000_000_000_000_019,
    }

    snapshot = PortfolioSnapshot.from_dict(values)

    assert snapshot.to_dict() == values


def test_position_event_classes_expose_create_surface() -> None:
    """
    Test position event classes expose create surface.
    """
    assert hasattr(PositionOpened, "position_id")
    assert hasattr(PositionOpened, "quantity")
    assert hasattr(PositionOpened, "realized_pnl")
    assert hasattr(PositionChanged, "peak_quantity")
    assert hasattr(PositionChanged, "realized_pnl")
    assert hasattr(PositionClosed, "closing_order_id")
    assert hasattr(PositionClosed, "ts_closed")
