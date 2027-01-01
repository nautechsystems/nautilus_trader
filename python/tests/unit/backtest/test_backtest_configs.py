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
Test backtest configs behavior.
"""

from __future__ import annotations

import datetime as dt
import subprocess
import sys
from collections.abc import Callable
from decimal import Decimal

import pandas as pd
import pytest

from nautilus_trader.backtest import BacktestDataConfig
from nautilus_trader.backtest import BacktestEngineConfig
from nautilus_trader.backtest import BacktestRunConfig
from nautilus_trader.backtest import BacktestVenueConfig
from nautilus_trader.backtest import CfdSwapModule
from nautilus_trader.backtest import CfdSwapRate
from nautilus_trader.backtest import FXRolloverInterestModule
from nautilus_trader.backtest import InterestRateRecord
from nautilus_trader.common import CacheConfig
from nautilus_trader.common import LoggerConfig
from nautilus_trader.common import MessageBusConfig
from nautilus_trader.config import LiveNodeConfig
from nautilus_trader.core import UUID4
from nautilus_trader.data import DataEngineConfig
from nautilus_trader.execution import BestPriceFillModel
from nautilus_trader.execution import CappedOptionFeeModel
from nautilus_trader.execution import ExecutionEngineConfig
from nautilus_trader.execution import FeeModel
from nautilus_trader.execution import StaticLatencyModel
from nautilus_trader.execution import TieredNotionalOptionFeeModel
from nautilus_trader.live import PortfolioConfig
from nautilus_trader.model import AccountType
from nautilus_trader.model import BarAggregation
from nautilus_trader.model import BarSpecification
from nautilus_trader.model import BookType
from nautilus_trader.model import ClientId
from nautilus_trader.model import Currency
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import LeveragedMarginModel
from nautilus_trader.model import Money
from nautilus_trader.model import NautilusDataType
from nautilus_trader.model import NautilusInstrumentType
from nautilus_trader.model import NautilusRecordType
from nautilus_trader.model import OmsType
from nautilus_trader.model import OtoTriggerMode
from nautilus_trader.model import PriceType
from nautilus_trader.model import StandardMarginModel
from nautilus_trader.persistence import CatalogBackend
from nautilus_trader.persistence import DataCatalogConfig
from nautilus_trader.persistence import RotationConfig
from nautilus_trader.persistence import RotationMode
from nautilus_trader.persistence import StreamingConfig
from nautilus_trader.risk import RiskEngineConfig
from nautilus_trader.trading import ImportableControllerConfig


def test_engine_config_defaults() -> None:
    """
    Test engine config defaults.
    """
    config = BacktestEngineConfig()
    assert config.load_state is False
    assert config.save_state is False
    assert config.shutdown_on_error is False
    assert config.bypass_logging is False
    assert config.run_analysis is True
    assert config.timeout_connection_secs == 60.0
    assert config.timeout_reconciliation_secs == 30.0
    assert config.timeout_portfolio_secs == 10.0
    assert config.timeout_disconnection_secs == 10.0
    assert config.delay_post_stop_secs == 10.0


def test_engine_config_with_params() -> None:
    """
    Test engine config with params.
    """
    instance_id = UUID4()
    logging = LoggerConfig(print_config=True)

    config = BacktestEngineConfig(
        load_state=True,
        save_state=True,
        shutdown_on_error=True,
        bypass_logging=True,
        run_analysis=False,
        timeout_connection_secs=11,
        timeout_reconciliation_secs=22,
        timeout_portfolio_secs=33,
        timeout_disconnection_secs=44,
        delay_post_stop_secs=55,
        logging=logging,
        instance_id=instance_id,
    )

    assert config.load_state is True
    assert config.save_state is True
    assert config.shutdown_on_error is True
    assert config.bypass_logging is True
    assert config.run_analysis is False
    assert config.timeout_connection_secs == 11.0
    assert config.timeout_reconciliation_secs == 22.0
    assert config.timeout_portfolio_secs == 33.0
    assert config.timeout_disconnection_secs == 44.0
    assert config.delay_post_stop_secs == 55.0
    assert config.logging.print_config is True
    assert config.instance_id == instance_id


def test_engine_config_accepts_fractional_timeouts() -> None:
    """
    Test engine config accepts fractional float timeout values.
    """
    config = BacktestEngineConfig(
        timeout_connection_secs=1.5,
        timeout_reconciliation_secs=2.25,
        timeout_portfolio_secs=0.5,
        timeout_disconnection_secs=0.0,
        delay_post_stop_secs=3.75,
    )

    assert config.timeout_connection_secs == 1.5
    assert config.timeout_reconciliation_secs == 2.25
    assert config.timeout_portfolio_secs == 0.5
    assert config.timeout_disconnection_secs == 0.0
    assert config.delay_post_stop_secs == 3.75


@pytest.mark.parametrize("value", [-1.0, float("nan"), float("inf"), 18_446_744_074.5])
def test_engine_config_rejects_invalid_timeout(value: float) -> None:
    """
    Test engine config rejects negative, NaN, infinite, and overflowing timeouts.
    """
    with pytest.raises(ValueError, match="timeout_connection_secs"):
        BacktestEngineConfig(timeout_connection_secs=value)


def test_engine_config_repr() -> None:
    """
    Test engine config repr.
    """
    config = BacktestEngineConfig()
    assert "BacktestEngineConfig" in repr(config)


def test_engine_config_sub_configs_default_to_none() -> None:
    """
    Test engine config sub configs default to none.
    """
    config = BacktestEngineConfig()
    assert config.cache is None
    assert config.msgbus is None
    assert config.data_engine is None
    assert config.risk_engine is None
    assert config.exec_engine is None
    assert config.portfolio is None


def test_engine_config_accepts_sub_configs() -> None:
    """
    Test engine config accepts sub configs.
    """
    data_engine = DataEngineConfig(debug=True)
    risk_engine = RiskEngineConfig(bypass=True, max_order_submit_rate="250/00:00:05")
    exec_engine = ExecutionEngineConfig(load_cache=False)
    cache = CacheConfig()
    msgbus = MessageBusConfig()
    portfolio = PortfolioConfig()

    config = BacktestEngineConfig(
        data_engine=data_engine,
        risk_engine=risk_engine,
        exec_engine=exec_engine,
        cache=cache,
        msgbus=msgbus,
        portfolio=portfolio,
    )

    assert config.data_engine is not None
    assert config.data_engine.debug is True
    assert config.risk_engine is not None
    assert config.risk_engine.bypass is True
    assert config.risk_engine.max_order_submit_rate == "250/00:00:05"
    assert config.exec_engine is not None
    assert config.exec_engine.load_cache is False
    assert config.cache is not None
    assert config.msgbus is not None
    assert config.portfolio is not None


def test_engine_config_accepts_controller_config() -> None:
    """
    Test engine config accepts controller config.
    """
    controller = ImportableControllerConfig(
        controller_path="tests.unit.common.actor:StrategyCreatingController",
        config_path="tests.unit.common.actor:TestControllerConfig",
        config={"actor_id": "Controller-001"},
    )

    config = BacktestEngineConfig(controller=controller)

    assert config.controller is not None
    assert config.controller.controller_path == "tests.unit.common.actor:StrategyCreatingController"


@pytest.mark.parametrize("config_type", [BacktestEngineConfig, LiveNodeConfig])
def test_engine_config_accepts_streaming_and_catalog_configs(
    config_type: type[BacktestEngineConfig | LiveNodeConfig],
) -> None:
    """
    Test engine config retains streaming and catalog configs.
    """
    promotion_catalog = DataCatalogConfig(path="bucket/output", fs_protocol="s3")

    streaming = StreamingConfig(
        writer_path="/data/stream",
        catalog=promotion_catalog,
        flush_interval_ms=250,
        replace_existing=True,
    )

    catalog = DataCatalogConfig(path="/data/input", name="history")

    config = config_type(streaming=streaming, catalogs=[catalog])

    assert type(config.streaming) is StreamingConfig
    assert config.streaming.writer_path == "/data/stream"
    assert config.streaming.catalog == promotion_catalog
    assert config.streaming.flush_interval_ms == 250
    assert config.streaming.replace_existing is True
    assert config.catalogs == [catalog]


def test_data_catalog_config_exposes_constructor_values() -> None:
    """
    Test data catalog config keeps every constructor value and parses the codec name.
    """
    config = DataCatalogConfig(
        path="bucket/catalog",
        fs_protocol="s3",
        catalog_backend=CatalogBackend.External("DuckLake"),
        params={"snapshot_id": 7},
        name="history",
        read_only=True,
        fs_rust_storage_options={"region": "eu-west-1"},
        batch_size=512,
        compression="ZSTD",
        max_row_group_size=2048,
    )

    assert config.path == "bucket/catalog"
    assert config.fs_protocol == "s3"
    assert config.catalog_backend == CatalogBackend.External("DuckLake")
    assert config.params == {"snapshot_id": 7}
    assert config.name == "history"
    assert config.read_only is True
    assert config.fs_rust_storage_option_keys == ["region"]
    assert config.batch_size == 512
    assert config.compression == "zstd"
    assert config.max_row_group_size == 2048


def test_data_catalog_config_defaults_typed_settings_to_none() -> None:
    """
    Test data catalog config leaves the typed settings to the backend defaults.
    """
    config = DataCatalogConfig(path="/data/catalog")

    assert config.batch_size is None
    assert config.compression is None
    assert config.max_row_group_size is None


def test_data_catalog_config_repr_redacts_storage_option_values() -> None:
    """
    Test data catalog config repr shows storage option keys with redacted values.
    """
    config = DataCatalogConfig(
        path="bucket/catalog",
        fs_protocol="s3",
        fs_rust_storage_options={"aws_secret_access_key": "catalog-secret-sentinel"},
    )

    result = repr(config)

    assert "catalog-secret-sentinel" not in result
    assert 'fs_rust_storage_options: Some({"aws_secret_access_key": <redacted>})' in result


@pytest.mark.parametrize("compression", ["lzo", "zip"])
def test_data_catalog_config_rejects_unsupported_compression(compression: str) -> None:
    """
    Test data catalog config rejects LZO and unknown codec names at construction.
    """
    with pytest.raises(ValueError, match="unknown compression") as exc_info:
        DataCatalogConfig(path="/data/catalog", compression=compression)

    assert str(exc_info.value) == (
        f"unknown compression `{compression}`; "
        "valid values: uncompressed, snappy, gzip, brotli, lz4, zstd"
    )


@pytest.mark.parametrize("field", ["batch_size", "max_row_group_size"])
def test_data_catalog_config_rejects_zero_count(field: str) -> None:
    """
    Test data catalog config rejects a zero row count at construction.
    """
    with pytest.raises(ValueError, match=f"invalid {field}") as exc_info:
        DataCatalogConfig(path="/data/catalog", **{field: 0})

    assert str(exc_info.value) == (
        f"invalid {field}: must be a positive number of rows; omit the field for the backend default"
    )


def test_streaming_config_defaults_to_feather_without_catalog() -> None:
    """
    Test streaming config keeps only Feather files when no catalog is configured.
    """
    config = StreamingConfig(writer_path="/data/stream")

    assert config.writer_path == "/data/stream"
    assert config.catalog is None
    assert config.writer_backend == "Feather"
    assert config.flush_interval_ms == 1000
    assert config.replace_existing is False
    assert config.rotation_config.mode == RotationMode.NO_ROTATION
    assert config.rotation_config.timezone is None
    assert config.promotion_interval_ms is None
    assert config.promote_on_close is True
    assert config.delete_feather_after_promotion is False
    assert config.use_ts_event_for_ts_init is False


def test_streaming_config_consumes_promotion_options() -> None:
    """
    Test streaming config retains typed promotion options for its catalog.
    """
    catalog = DataCatalogConfig(path="/data/catalog")

    config = StreamingConfig(
        writer_path="/data/stream",
        catalog=catalog,
        promotion_interval_ms=5_000,
        promote_on_close=False,
        delete_feather_after_promotion=True,
        use_ts_event_for_ts_init=True,
    )

    assert config.catalog == catalog
    assert config.writer_backend == "Parquet"
    assert config.promotion_interval_ms == 5_000
    assert config.promote_on_close is False
    assert config.delete_feather_after_promotion is True
    assert config.use_ts_event_for_ts_init is True


def test_streaming_config_writer_backend_follows_external_catalog() -> None:
    """
    Test an external catalog backend selects the writer factory of the same name.
    """
    config = StreamingConfig(
        writer_path="/data/stream",
        catalog=DataCatalogConfig(
            path="/data/catalog",
            catalog_backend=CatalogBackend.External("DuckLake"),
        ),
    )

    assert config.writer_backend == "DuckLake"


def test_streaming_config_exposes_scheduled_rotation() -> None:
    """
    Test streaming config exposes scheduled rotation with its timezone.
    """
    config = StreamingConfig(
        writer_path="/data/stream",
        rotation_config=RotationConfig.scheduled_dates(
            5_000,
            750,
            timezone="Australia/Sydney",
        ),
    )

    assert config.rotation_config.mode == RotationMode.SCHEDULED_DATES
    assert config.rotation_config.interval_ns == 5_000
    assert config.rotation_config.schedule_ns == 750
    assert config.rotation_config.timezone == "Australia/Sydney"
    assert config.rotation_config.max_size is None


def test_rotation_config_scheduled_dates_defaults_to_utc() -> None:
    """
    Test scheduled rotation defaults to UTC, matching v1.
    """
    rotation = RotationConfig.scheduled_dates(5_000, 750)

    assert rotation.timezone == "UTC"


@pytest.mark.parametrize(
    ("create", "field"),
    [
        (lambda: RotationConfig.size(0), "rotation_config.max_size"),
        (lambda: RotationConfig.interval(0), "rotation_config.interval_ns"),
        (lambda: RotationConfig.scheduled_dates(0, 0), "rotation_config.interval_ns"),
        (
            lambda: RotationConfig.scheduled_dates(1, 0, timezone="Mars/Olympus_Mons"),
            "rotation_config.timezone",
        ),
    ],
)
def test_rotation_config_rejects_invalid_parameters(
    create: Callable[[], RotationConfig],
    field: str,
) -> None:
    """
    Test rotation constructors reject zero sizes, zero intervals, and unknown timezones.
    """
    with pytest.raises(ValueError, match=f"invalid {field}"):
        create()


def test_streaming_config_types_are_enums() -> None:
    """
    Test streaming config keeps its type selectors and record filters as enums.
    """
    config = StreamingConfig(
        writer_path="/data/output",
        data_types=[NautilusDataType.QuoteTick, NautilusRecordType.OrderFilled],
        instrument_types=[NautilusInstrumentType.Equity],
        record_filters={NautilusRecordType.AccountState: ["SIM-001"]},
    )

    assert config.data_types == [NautilusDataType.QuoteTick]
    assert config.record_types == [NautilusRecordType.OrderFilled]
    assert config.instrument_types == [NautilusInstrumentType.Equity]
    assert config.record_filters == {NautilusRecordType.AccountState: ["SIM-001"]}


@pytest.mark.parametrize(
    ("kwargs", "message"),
    [
        ({"data_types": ["quotes"]}, "streaming type must be NautilusDataType"),
        ({"record_types": ["order_filled"]}, "record_type must be NautilusRecordType"),
        ({"instrument_types": ["equity"]}, "instrument_type must be NautilusInstrumentType"),
        ({"record_filters": {"account_state": None}}, "record_type must be NautilusRecordType"),
    ],
)
def test_streaming_config_rejects_type_strings(kwargs: dict, message: str) -> None:
    """
    Test streaming config rejects strings where it expects type enums.
    """
    with pytest.raises(TypeError, match=message):
        StreamingConfig(writer_path="/data/output", **kwargs)


def test_streaming_config_rejects_flat_rotation_arguments() -> None:
    """
    Test streaming config takes rotation only through `rotation_config`.
    """
    with pytest.raises(TypeError, match="rotation_mode"):
        StreamingConfig(writer_path="/data/stream", rotation_mode="SIZE")


def test_venue_config_required_params() -> None:
    """
    Test venue config required params.
    """
    config = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
    )

    assert config.name == "SIM"
    assert config.oms_type == OmsType.HEDGING
    assert config.account_type == AccountType.MARGIN
    assert config.book_type == BookType.L1_MBP
    assert config.starting_balances == ["1_000_000 USD"]
    assert config.default_leverage is None


def test_venue_config_accepts_enum_strings_and_defaults_book_type() -> None:
    """
    Test venue config accepts compatible enum strings and defaults the book type.
    """
    config = BacktestVenueConfig(
        name="SIM",
        oms_type="HEDGING",
        account_type="MARGIN",
        starting_balances=["1_000_000 USD"],
        oto_trigger_mode="FULL",
    )

    assert config.oms_type == OmsType.HEDGING
    assert config.account_type == AccountType.MARGIN
    assert config.book_type == BookType.L1_MBP
    assert config.oto_trigger_mode == OtoTriggerMode.FULL
    assert config.futures_settlement_option_ids == set()


def test_venue_config_futures_settlement_option_ids() -> None:
    """
    Test the venue retains each option ID selected for futures settlement.
    """
    option_ids = {InstrumentId.from_str("CALL.SIM"), InstrumentId.from_str("PUT.SIM")}

    config = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["100000 USD"],
        futures_settlement_option_ids=option_ids,
    )

    assert config.futures_settlement_option_ids == option_ids


def test_venue_config_rejects_settlement_option_from_a_different_venue() -> None:
    """
    Test the option must belong to the configured venue.
    """
    with pytest.raises(ValueError, match="futures_settlement_option_ids"):
        BacktestVenueConfig(
            name="SIM",
            oms_type=OmsType.NETTING,
            account_type=AccountType.MARGIN,
            starting_balances=["100000 USD"],
            futures_settlement_option_ids={InstrumentId.from_str("CALL.OTHER")},
        )


def test_venue_config_optional_params() -> None:
    """
    Test venue config optional params.
    """
    instrument_id = InstrumentId.from_str("BTCUSDT.BINANCE")
    fill_model = BestPriceFillModel(prob_fill_on_limit=0.9, prob_slippage=0.1)
    margin_model = StandardMarginModel()
    latency_model = StaticLatencyModel(base_latency_nanos=1_000)

    module = FXRolloverInterestModule(
        records=[InterestRateRecord(location="USD", time="17:00", value=Decimal("0.01"))],
    )

    config = BacktestVenueConfig(
        name="BINANCE",
        oms_type=OmsType.NETTING,
        account_type=AccountType.CASH,
        book_type=BookType.L2_MBP,
        starting_balances=["10 BTC", "100_000 USDT"],
        routing=True,
        frozen_account=True,
        reject_stop_orders=True,
        support_gtd_orders=False,
        support_contingent_orders=False,
        use_position_ids=False,
        use_random_ids=True,
        use_reduce_only=True,
        bar_execution=False,
        bar_adaptive_high_low_ordering=True,
        trade_execution=False,
        use_market_order_acks=True,
        liquidity_consumption=False,
        allow_cash_borrowing=True,
        queue_position=True,
        oto_trigger_mode=OtoTriggerMode.FULL,
        base_currency=Currency.from_str("USDT"),
        default_leverage=Decimal(5),
        leverages={instrument_id: Decimal(3)},
        fill_model=fill_model,
        margin_model=margin_model,
        latency_model=latency_model,
        modules=[module],
        price_protection_points=7,
        use_message_queue=False,
        defer_option_settlement=False,
    )

    assert config.name == "BINANCE"
    assert config.routing is True
    assert config.frozen_account is True
    assert config.reject_stop_orders is True
    assert config.support_gtd_orders is False
    assert config.support_contingent_orders is False
    assert config.use_position_ids is False
    assert config.use_random_ids is True
    assert config.use_reduce_only is True
    assert config.use_message_queue is False
    assert config.bar_execution is False
    assert config.bar_adaptive_high_low_ordering is True
    assert config.trade_execution is False
    assert config.use_market_order_acks is True
    assert config.liquidity_consumption is False
    assert config.allow_cash_borrowing is True
    assert config.queue_position is True
    assert config.oto_trigger_mode == OtoTriggerMode.FULL
    assert config.defer_option_settlement is False
    assert config.base_currency == Currency.from_str("USDT")
    assert config.default_leverage == Decimal(5)
    assert config.leverages == {instrument_id: Decimal(3)}
    assert isinstance(config.margin_model, StandardMarginModel)
    assert isinstance(config.fill_model, BestPriceFillModel)
    assert isinstance(config.latency_model, StaticLatencyModel)
    assert len(config.modules) == 1
    assert isinstance(config.modules[0], FXRolloverInterestModule)
    assert config.fee_model is None
    assert config.price_protection_points == 7


@pytest.mark.parametrize("margin_model", [StandardMarginModel(), LeveragedMarginModel()])
def test_venue_config_round_trips_margin_models(margin_model: object) -> None:
    """
    Test venue config round trips each built-in margin model.
    """
    config = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        margin_model=margin_model,
    )

    assert type(config.margin_model) is type(margin_model)


@pytest.mark.parametrize(
    ("model_field", "expected_model"),
    [
        ("margin_model", "MarginModel"),
        ("latency_model", "LatencyModel"),
    ],
)
def test_venue_config_rejects_unsupported_models(
    model_field: str,
    expected_model: str,
) -> None:
    """
    Test venue config rejects unsupported model objects.
    """
    with pytest.raises(TypeError, match=rf"^Cannot convert object to {expected_model}$"):
        BacktestVenueConfig(
            name="SIM",
            oms_type=OmsType.HEDGING,
            account_type=AccountType.MARGIN,
            book_type=BookType.L1_MBP,
            starting_balances=["1_000_000 USD"],
            **{model_field: object()},
        )


def test_venue_config_defaults() -> None:
    """
    Test venue config defaults.
    """
    config = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
    )

    assert config.bar_execution is True
    assert config.trade_execution is True
    assert config.use_message_queue is True
    assert config.defer_option_settlement is True


@pytest.mark.parametrize(
    ("fee_model", "expected_repr"),
    [
        (
            CappedOptionFeeModel(
                maker_rate=Decimal("0.0001"),
                taker_rate=Decimal("0.0003"),
            ),
            "fee_model: Some(CappedOption(",
        ),
        (
            TieredNotionalOptionFeeModel(
                maker_rate=Decimal("0.0002"),
                taker_rate=Decimal("0.0005"),
            ),
            "fee_model: Some(TieredNotionalOption(",
        ),
    ],
)
def test_venue_config_accepts_option_fee_models(fee_model: object, expected_repr: object) -> None:
    """
    Test venue config accepts option fee models.
    """
    config = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        fee_model=fee_model,
    )

    assert expected_repr in repr(config)
    assert isinstance(config.fee_model, type(fee_model))


def test_venue_config_accepts_custom_fee_model_through_run_config_clone() -> None:
    """
    Test venue config accepts custom fee model through run config clone.
    """

    class CustomFeeModel(FeeModel):
        """
        Collect custom fee model tests.
        """

        def get_commission(
            self,
            _order: object,
            _fill_quantity: object,
            _fill_px: object,
            _instrument: object,
        ) -> object:
            """
            Get commission.
            """
            return Money.from_str("1.23 USD")

    fee_model = CustomFeeModel()

    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        fee_model=fee_model,
    )

    run_config = BacktestRunConfig(venues=[venue], data=[])

    assert venue.fee_model is fee_model
    assert run_config.venues[0].fee_model is fee_model


def test_venue_config_repr() -> None:
    """
    Test venue config repr.
    """
    config = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
    )

    assert "BacktestVenueConfig" in repr(config)


def test_data_config_minimal() -> None:
    """
    Test data config minimal.
    """
    instrument_id = InstrumentId.from_str("EUR/USD.SIM")

    config = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=instrument_id,
    )

    assert config.data_type == NautilusDataType.QuoteTick
    assert config.catalog.path == "/data/catalog"
    assert config.instrument_id == instrument_id


@pytest.mark.parametrize(
    "field",
    [
        "catalog_path",
        "catalog_backend",
        "catalog_fs_protocol",
        "catalog_fs_storage_options",
        "catalog_fs_rust_storage_options",
    ],
)
def test_data_config_rejects_removed_catalog_arguments(field: str) -> None:
    """
    Test flat catalog arguments fail explicitly.
    """
    with pytest.raises(TypeError, match=field):
        BacktestDataConfig(
            data_type=NautilusDataType.QuoteTick,
            catalog=DataCatalogConfig(path="/data/catalog"),
            instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
            **{field: "removed"},
        )


@pytest.mark.parametrize("path", ["", "   "])
def test_data_config_rejects_empty_catalog_path(path: str) -> None:
    """
    Test nested catalog paths retain nonempty validation.
    """
    with pytest.raises(ValueError, match=r"catalog\.path"):
        BacktestDataConfig(
            data_type=NautilusDataType.QuoteTick,
            catalog=DataCatalogConfig(path=path),
            instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
        )


def test_data_config_requires_identifier() -> None:
    """
    Test data config requires identifier.
    """
    with pytest.raises(ValueError, match="instrument_id"):
        BacktestDataConfig(
            data_type=NautilusDataType.QuoteTick,
            catalog=DataCatalogConfig(path="/data/catalog"),
        )


def test_data_config_with_instrument_id() -> None:
    """
    Test data config with instrument id.
    """
    instrument_id = InstrumentId.from_str("EUR/USD.SIM")

    config = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=instrument_id,
    )

    assert config.instrument_id == instrument_id


def test_data_config_readback_redacts_storage_option_values() -> None:
    """
    Test data config readback redacts storage option values.
    """
    instrument_id = InstrumentId.from_str("EUR/USD.SIM")
    client_id = ClientId("CATALOG")
    bar_spec = BarSpecification(1, BarAggregation.MINUTE, PriceType.LAST)

    config = BacktestDataConfig(
        data_type=NautilusDataType.Bar,
        catalog=DataCatalogConfig(
            path="/data/catalog",
            fs_protocol="s3",
            catalog_backend=CatalogBackend.External("Research"),
            name="history",
            read_only=True,
            batch_size=512,
            compression="snappy",
            max_row_group_size=2048,
            params={"snapshot_id": 7},
            fs_rust_storage_options={"access_key": "secret", "region": "ap-southeast-2"},
        ),
        instrument_ids=[instrument_id],
        start_time=1,
        end_time=2,
        filter_expr="field('price') > 0",
        client_id=client_id,
        metadata={"source": "historical"},
        bar_spec=bar_spec,
        bar_types=["EUR/USD.SIM-1-MINUTE-LAST-EXTERNAL"],
        optimize_file_loading=True,
    )

    assert config.catalog.path == "/data/catalog"
    assert config.catalog.fs_protocol == "s3"
    assert config.catalog.catalog_backend == CatalogBackend.External("Research")
    assert config.catalog.name == "history"
    assert config.catalog.read_only is True
    assert config.catalog.batch_size == 512
    assert config.catalog.compression == "snappy"
    assert config.catalog.max_row_group_size == 2048
    assert config.catalog.params == {"snapshot_id": 7}
    assert config.catalog.fs_rust_storage_option_keys == ["access_key", "region"]
    assert not hasattr(config.catalog, "fs_rust_storage_options")
    assert config.instrument_ids == [instrument_id]
    assert config.start_time == 1
    assert config.end_time == 2
    assert config.filter_expr == "field('price') > 0"
    assert config.client_id == client_id
    assert config.metadata == {"source": "historical"}
    assert config.bar_spec == bar_spec
    assert config.bar_types == ["EUR/USD.SIM-1-MINUTE-LAST-EXTERNAL"]
    assert config.optimize_file_loading is True
    assert config.instrument_type is None
    assert config.params is None


def test_data_config_accepts_instrument_type_and_params() -> None:
    """
    Test data config retains optional instrument_type and backend query params.
    """
    config = BacktestDataConfig(
        data_type=NautilusDataType.Instrument,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("AAPL.XNAS"),
        instrument_type=NautilusInstrumentType.Equity,
        params={"snapshot_id": 7},
    )

    assert config.instrument_type == NautilusInstrumentType.Equity
    assert config.params == {"snapshot_id": 7}


@pytest.mark.parametrize(
    ("kwargs", "expected"),
    [
        ({}, True),
        ({"batch_deltas": False}, False),
        ({"batch_deltas": True}, True),
    ],
)
def test_data_config_batch_deltas(kwargs: dict[str, bool], expected: bool) -> None:
    """
    Test data config batches book deltas by default and accepts an explicit setting.
    """
    config = BacktestDataConfig(
        data_type=NautilusDataType.OrderBookDelta,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
        **kwargs,
    )

    assert config.batch_deltas is expected


@pytest.mark.parametrize(
    "value",
    [
        1_700_000_000_000_000_000,
        "2023-11-14T22:13:20+00:00",
        dt.datetime(2023, 11, 14, 22, 13, 20, tzinfo=dt.UTC),
        pd.Timestamp("2023-11-14T22:13:20Z"),
    ],
)
def test_data_config_accepts_compatible_timestamp_inputs(value: object) -> None:
    """
    Test data config normalizes compatible timestamp inputs to nanoseconds.
    """
    config = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
        start_time=value,
        end_time=value,
    )

    assert config.start_time == 1_700_000_000_000_000_000
    assert config.end_time == 1_700_000_000_000_000_000


@pytest.mark.parametrize("data_type", ["QuoteTick", "quotes", "OrderBook", 3])
def test_data_config_rejects_non_enum_data_type(data_type: object) -> None:
    """
    Reject selectors that are not a NautilusDataType value.
    """
    with pytest.raises(TypeError):
        BacktestDataConfig(
            data_type=data_type,
            catalog=DataCatalogConfig(path="/data/catalog"),
        )


def test_data_config_exposes_the_data_type_enum() -> None:
    """
    Read the data type back as the same enum value.
    """
    config = BacktestDataConfig(
        data_type=NautilusDataType.OrderBookDepth,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    assert config.data_type == NautilusDataType.OrderBookDepth
    assert isinstance(config.data_type, NautilusDataType)


def test_data_config_accepts_the_instrument_family() -> None:
    """
    Select every instrument class through the Instrument data type.
    """
    config = BacktestDataConfig(
        data_type=NautilusDataType.Instrument,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("ETHUSDT-PERP.BINANCE"),
    )

    assert config.data_type == NautilusDataType.Instrument
    assert isinstance(config.data_type, NautilusDataType)


@pytest.mark.parametrize(
    "data_type",
    [
        NautilusDataType.Custom("Signal"),
        NautilusDataType("Defi"),
    ],
)
def test_data_config_rejects_unsupported_family(data_type: NautilusDataType) -> None:
    """
    Reject model families that config-driven backtests cannot load.
    """
    with pytest.raises(ValueError, match="data_type has unsupported value") as exc_info:
        BacktestDataConfig(
            data_type=data_type,
            catalog=DataCatalogConfig(path="/data/catalog"),
            instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
        )

    assert str(exc_info.value) == (
        f"data_type has unsupported value: {data_type} is not supported by BacktestDataConfig"
    )


def test_data_config_repr() -> None:
    """
    Test data config repr.
    """
    config = BacktestDataConfig(
        data_type=NautilusDataType.TradeTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    assert "BacktestDataConfig" in repr(config)


def test_data_config_repr_redacts_storage_option_values() -> None:
    """
    Test data config repr shows storage option keys with redacted values.
    """
    config = BacktestDataConfig(
        data_type=NautilusDataType.TradeTick,
        catalog=DataCatalogConfig(
            path="/data/catalog",
            fs_rust_storage_options={"aws_secret_access_key": "rust-secret-sentinel"},
        ),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    result = repr(config)

    assert "rust-secret-sentinel" not in result
    assert 'fs_rust_storage_options: Some({"aws_secret_access_key": <redacted>})' in result


def test_run_config_auto_id() -> None:
    """
    Test run config auto id.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    config = BacktestRunConfig(venues=[venue], data=[data])
    assert len(config.id) > 0


def test_run_config_explicit_id() -> None:
    """
    Test run config explicit id.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    config = BacktestRunConfig(venues=[venue], data=[data], id="my-run-001")
    assert config.id == "my-run-001"


def test_run_config_with_engine() -> None:
    """
    Test run config with engine.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    engine = BacktestEngineConfig(bypass_logging=True)
    config = BacktestRunConfig(venues=[venue], data=[data], engine=engine)
    assert len(config.id) > 0
    assert len(config.venues) == 1
    assert len(config.data) == 1
    assert config.engine.bypass_logging is True


def test_run_config_options_are_readable() -> None:
    """
    Test run config options are readable.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    config = BacktestRunConfig(
        venues=[venue],
        data=[data],
        chunk_size=100,
        raise_exception=True,
        dispose_on_completion=False,
        start=1,
        end=2,
    )

    assert config.chunk_size == 100
    assert config.raise_exception is True
    assert config.dispose_on_completion is False
    assert config.start == 1
    assert config.end == 2


def test_run_config_accepts_compatible_timestamp_inputs() -> None:
    """
    Test run config normalizes compatible timestamp inputs to nanoseconds.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type="HEDGING",
        account_type="MARGIN",
        starting_balances=["1_000_000 USD"],
    )

    config = BacktestRunConfig(
        venues=[venue],
        data=[],
        start="2023-11-14T22:13:20+00:00",
        end=dt.datetime(2023, 11, 14, 22, 13, 20, tzinfo=dt.UTC),
    )

    assert config.start == 1_700_000_000_000_000_000
    assert config.end == 1_700_000_000_000_000_000


def test_run_config_repr() -> None:
    """
    Test run config repr.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    config = BacktestRunConfig(venues=[venue], data=[data])
    assert "BacktestRunConfig" in repr(config)


def test_run_config_chunk_size_zero_rejected() -> None:
    """
    Test run config chunk size zero rejected.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    with pytest.raises(ValueError, match="chunk_size"):
        BacktestRunConfig(venues=[venue], data=[data], chunk_size=0)


def test_cfd_swap_module_rollover_time_zone() -> None:
    """
    Test CFD swap module rollover time zone.
    """
    rates = [
        CfdSwapRate(
            instrument_id=InstrumentId.from_str("GOLD-CFD.SIM"),
            long_rate=Decimal("-0.0001"),
            short_rate=Decimal("0.0002"),
        ),
    ]

    module = CfdSwapModule(rates=rates, rollover_time_zone="America/New_York")

    assert "America/New_York" in repr(module)
    with pytest.raises(ValueError, match="Not/A_Zone"):
        CfdSwapModule(rates=rates, rollover_time_zone="Not/A_Zone")


def test_data_config_rejects_instrument_type_for_non_instrument_data() -> None:
    """
    Test data config rejects instrument_type when data_type is not Instrument.
    """
    with pytest.raises(ValueError, match="instrument_type"):
        BacktestDataConfig(
            data_type=NautilusDataType.QuoteTick,
            catalog=DataCatalogConfig(path="/data/catalog"),
            instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
            instrument_type=NautilusInstrumentType.Equity,
        )


def test_data_config_rejects_optimize_file_loading_in_params() -> None:
    """
    Test data config rejects optimize_file_loading inside params.
    """
    with pytest.raises(ValueError, match="optimize_file_loading"):
        BacktestDataConfig(
            data_type=NautilusDataType.QuoteTick,
            catalog=DataCatalogConfig(path="/data/catalog"),
            instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
            params={"optimize_file_loading": True},
        )


def test_data_config_rejects_only_last_in_params_for_instrument_data() -> None:
    """
    Test data config rejects only_last inside params for Instrument data.
    """
    with pytest.raises(ValueError, match="only_last"):
        BacktestDataConfig(
            data_type=NautilusDataType.Instrument,
            catalog=DataCatalogConfig(path="/data/catalog"),
            instrument_id=InstrumentId.from_str("AAPL.XNAS"),
            params={"only_last": True},
        )


@pytest.mark.parametrize(
    ("use_tracing", "expected"),
    [
        (False, False),
        (True, True),
    ],
)
def test_engine_config_use_tracing_initializes_kernel_tracing(
    use_tracing: bool,
    expected: bool,
) -> None:
    """
    Test BacktestEngine initializes the tracing subscriber when use_tracing is True.
    """
    script = (
        "from nautilus_trader.backtest import BacktestEngine, BacktestEngineConfig\n"
        "from nautilus_trader.common import LoggerConfig, tracing_is_initialized\n"
        "assert tracing_is_initialized() is False\n"
        "engine = BacktestEngine(\n"
        "    BacktestEngineConfig(\n"
        f"        logging=LoggerConfig(use_tracing={use_tracing!r}),\n"
        "        bypass_logging=False,\n"
        "        run_analysis=False,\n"
        "    ),\n"
        ")\n"
        f"assert tracing_is_initialized() is {expected!r}\n"
        "engine.dispose()\n"
    )
    completed = subprocess.run(
        [sys.executable, "-c", script],
        check=False,
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    assert completed.returncode == 0, completed.stderr
