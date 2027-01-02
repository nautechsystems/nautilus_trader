# %% [markdown]
# # Loading External Data
#
# Load CSV market data into the Parquet data catalog, then run a backtest with
# `BacktestNode`. This is a common workflow when you have historical data from an
# external vendor that is not directly supported by a NautilusTrader adapter.
#
# [View source on GitHub](https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/how_to/loading_external_data.py).

# %% [markdown]
# ## Prerequisites
#
# - Python 3.13-3.15 and a [matching NautilusTrader build](../getting_started/installation.md#match-examples-to-your-build)
#   that exports `EmaCross` from `nautilus_trader.trading`. For `2.0.0rc12`, use the
#   [matching example](https://github.com/nautechsystems/nautilus_trader/blob/v2.0.0rc12/docs/how_to/loading_external_data.py).
# - pandas (`pip install pandas`) if you load HistData CSV files.

# %%
import os
from decimal import Decimal
from pathlib import Path
from tempfile import mkdtemp

from nautilus_trader.backtest import BacktestNode
from nautilus_trader.common import LogLevel
from nautilus_trader.config import BacktestDataConfig
from nautilus_trader.config import BacktestEngineConfig
from nautilus_trader.config import BacktestRunConfig
from nautilus_trader.config import BacktestVenueConfig
from nautilus_trader.config import DataCatalogConfig
from nautilus_trader.config import LoggerConfig
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.model import AccountType
from nautilus_trader.model import Currency
from nautilus_trader.model import NautilusDataType
from nautilus_trader.model import OmsType
from nautilus_trader.model import Quantity
from nautilus_trader.persistence import ParquetDataCatalog
from nautilus_trader.testkit.providers import TestDataProvider
from nautilus_trader.testkit.providers import TestInstrumentProvider
from nautilus_trader.trading import EmaCross
from nautilus_trader.trading import EmaCrossConfig


# %% [markdown]
# ## Load and wrangle the data
#
# Extract an [EUR/USD HistData ASCII tick archive](https://www.histdata.com/download-free-forex-historical-data/?/ascii/tick-data-quotes/)
# into `~/Downloads/Data/HISTDATA/`. To use another location, set `NAUTILUS_DATA_DIR`
# to the parent of `HISTDATA`. The example loads the first `DAT_ASCII_EURUSD_T_*.csv`
# or `.csv.gz` file in name order. For a renamed archive, set `file_pattern` to its
# CSV filename, such as `EURUSD.csv`. To use a different pair, change the file pattern
# and instrument together.
#
# HistData timestamps use UTC-05:00 year-round. The fixed-offset loader ships in
# 2.0.0rc12 and later builds. The 2.0.0rc11 wheel treats raw HistData timestamps
# as UTC and replays ticks five hours early.
#
# With no CSV files in `HISTDATA`, the guide uses 20,000 sample AUD/USD quote ticks.
# It reads them from `test_data/` in a checkout or downloads them when using a wheel.

# %%
DATA_DIR = Path(os.environ.get("NAUTILUS_DATA_DIR", "~/Downloads/Data")).expanduser() / "HISTDATA"
file_pattern = "DAT_ASCII_EURUSD_T_*.csv*"

csv_files = sorted(
    path
    for path in DATA_DIR.glob("*.csv*")
    if path.is_file() and path.name.endswith((".csv", ".csv.gz"))
)
raw_files = [path for path in csv_files if path.match(file_pattern)]
if csv_files and not raw_files:
    raise ValueError(f"No CSV files in {DATA_DIR} match {file_pattern!r}. Check file_pattern.")

raw_files

# %%
if raw_files:
    instrument = TestInstrumentProvider.default_fx_ccy("EUR/USD")
    quotes = TestDataProvider.quotes_from_histdata_csv(instrument, raw_files[0])
else:
    instrument = TestInstrumentProvider.default_fx_ccy("AUD/USD")
    quotes = TestDataProvider.quotes_from_truefx_csv(
        instrument,
        "truefx/audusd-ticks.csv",
        max_rows=20_000,
    )

if not quotes:
    raise ValueError(f"No quotes in {raw_files[0] if raw_files else 'the AUD/USD sample'}")

# Vendor exports are not always monotonic; the catalog requires ascending timestamps
quotes.sort(key=lambda tick: tick.ts_init)

# %% [markdown]
# ## Write to the data catalog
#
# Write the instrument and quote ticks to a new `external-data-catalog-*` directory
# under the working directory. Use the printed path to reopen the catalog for future runs.

# %%
catalog_path = mkdtemp(prefix="external-data-catalog-", dir=Path.cwd())
print(f"Catalog: {catalog_path}")
catalog = ParquetDataCatalog(catalog_path)

# %%
catalog.write_instruments([instrument])
catalog.write_quotes(quotes)

# %%
# Verify instruments written to catalog
catalog.instruments()

# %%
start = quotes[0].ts_init
end = quotes[-1].ts_init

quotes = catalog.query_quotes(identifiers=[instrument.id.value], start=start, end=end)
quotes[:10]

# %% [markdown]
# ## Configure and run the backtest
#
# Set up venue and data configs, build the node, then register the built-in
# `EmaCross` strategy. It submits equal-sized orders in alternating directions.
# With netting, an opposite full fill closes the position. Hedging would open
# separate positions instead. The same node and strategy pattern carries forward to
# live trading with `LiveNode`.

# %%
instrument = catalog.instruments()[0]

venue_configs = [
    BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        base_currency=Currency.from_str("USD"),
        starting_balances=["1000000 USD"],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.00002"),
            taker_rate=Decimal("0.00002"),
        ),
    ),
]

data_configs = [
    BacktestDataConfig(
        catalog=DataCatalogConfig(path=catalog_path),
        data_type=NautilusDataType.QuoteTick,
        instrument_id=instrument.id,
        start_time=start,
        end_time=end,
    ),
]

config = BacktestRunConfig(
    engine=BacktestEngineConfig(
        logging=LoggerConfig(stdout_level=LogLevel.ERROR),
    ),
    data=data_configs,
    venues=venue_configs,
)

# %%
node = BacktestNode(configs=[config])
node.build()
node.add_strategy(
    config.id,
    EmaCross(
        EmaCrossConfig(
            instrument_id=instrument.id,
            trade_size=Quantity.from_int(1_000_000),
            fast_period=10,
            slow_period=20,
        ),
    ),
)

[result] = node.run()

# %%
result
