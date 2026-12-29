# %% [markdown]
# # Backtest (High-Level API)
#
# Use `BacktestNode` for config-driven backtesting with the Parquet data catalog.
# This is the recommended path for production workflows because the strategies,
# actors, and execution algorithms you build here carry forward to live trading
# with `LiveNode`.
#
# This tutorial loads FX quote tick data, writes it to a catalog, and backtests
# an EMA cross strategy on a simulated FX ECN venue.
#
# [View source on GitHub](https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/getting_started/backtest_high_level.py).

# %% [markdown]
# ## Prerequisites
# - Python 3.13-3.15
# - [NautilusTrader](https://pypi.org/project/nautilus_trader/) 2.x installed
#   (`pip install -U --pre nautilus_trader`). Include `--pre` while 2.x ships as
#   `2.0.0rcN` so pip considers release candidates.
# - pandas (`pip install pandas`). The wheel declares no runtime dependencies.

# %%
import os
from decimal import Decimal
from pathlib import Path
from tempfile import TemporaryDirectory

import pandas as pd

from nautilus_trader.backtest import BacktestNode
from nautilus_trader.common import LogLevel
from nautilus_trader.config import BacktestDataConfig
from nautilus_trader.config import BacktestEngineConfig
from nautilus_trader.config import BacktestRunConfig
from nautilus_trader.config import BacktestVenueConfig
from nautilus_trader.config import DataCatalogConfig
from nautilus_trader.config import LoggerConfig
from nautilus_trader.core.datetime import dt_to_unix_nanos
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.model import AccountType
from nautilus_trader.model import BookType
from nautilus_trader.model import Currency
from nautilus_trader.model import OmsType
from nautilus_trader.model import Quantity
from nautilus_trader.model import NautilusDataType
from nautilus_trader.persistence import ParquetDataCatalog
from nautilus_trader.testkit.providers import TestDataProvider
from nautilus_trader.testkit.providers import TestInstrumentProvider
from nautilus_trader.trading import EmaCross
from nautilus_trader.trading import EmaCrossConfig


# %% [markdown]
# ## Load the sample data
#
# The tutorial needs no manual download: `TestDataProvider` supplies AUD/USD quote
# ticks, read from the local `test_data/` directory in a source checkout and
# downloaded from GitHub otherwise, so a wheel install needs network access. We take
# the first 20,000 to keep the run short.
#
# To replay a longer history, download EUR/USD ASCII tick data from
# [histdata.com](https://www.histdata.com/download-free-forex-historical-data/?/ascii/tick-data-quotes/)
# and extract the CSV files into `~/Downloads/Data/HISTDATA/` (or set the
# `NAUTILUS_DATA_DIR` environment variable to the parent directory containing a
# `HISTDATA` subfolder). The tutorial loads the first matching file in name order,
# such as `DAT_ASCII_EURUSD_T_202410.csv` for October 2024. It also accepts `.csv.gz`.
# A full month can contain millions of ticks. The catalog write can take several minutes.
#
# [HistData](https://www.histdata.com/f-a-q/) uses UTC-05:00 year-round. For raw
# HistData files, use a [source build](installation#from-source) with the fixed-offset
# loader. The 2.0.0rc11 wheel treats these timestamps as UTC and replays ticks five hours early.

# %%
DATA_DIR = Path(os.environ.get("NAUTILUS_DATA_DIR", "~/Downloads/Data")).expanduser() / "HISTDATA"

raw_files = sorted(
    path
    for path in DATA_DIR.glob("DAT_ASCII_EURUSD_T_*.csv*")
    if path.is_file() and path.name.endswith((".csv", ".csv.gz"))
)
raw_files

# %% [markdown]
# ## Load data into the catalog
#
# Both loaders parse vendor rows into Nautilus `QuoteTick` objects with a
# default notional size. HistData CSV files contain
# `timestamp, bid_price, ask_price, volume`. The loader ignores volume. The TrueFX sample contains
# `timestamp, bid, ask`.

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

# Vendor exports are not always monotonic; the catalog requires ascending timestamps
quotes.sort(key=lambda tick: tick.ts_init)

print(f"Loaded {len(quotes)} quote ticks for {instrument.id}")

# Preview: see first 2 ticks
quotes[0:2]

# %% [markdown]
# See the [Loading data](../concepts/data/) guide for more details.
#
# Write the instrument and ticks to a `ParquetDataCatalog` in a fresh temporary directory.
# Keep the directory until the backtest finishes.
#

# %%
catalog_dir = TemporaryDirectory()
CATALOG_PATH = catalog_dir.name

# Create a catalog instance
catalog = ParquetDataCatalog(CATALOG_PATH)

# Write instrument to the catalog
catalog.write_instruments([instrument])

# Write ticks to the catalog
catalog.write_quotes(quotes)

# %% [markdown]
# ## Query the catalog
#
# The catalog provides methods like `.instruments()` and `.query_quotes()`
# to query stored data and determine the available time range.

# %%
# Get list of all instruments in catalog
catalog.instruments()

# %%
# See 1st instrument from catalog
catalog.instruments()[0]

# %%
# Query quote ticks from catalog to determine the data range
all_quotes = catalog.query_quotes(identifiers=[instrument.id.value])
print(f"Total ticks in catalog: {len(all_quotes)}")
if all_quotes:
    # Get timestamps from the data
    first_tick_time = pd.Timestamp(all_quotes[0].ts_init, unit="ns", tz="UTC")
    last_tick_time = pd.Timestamp(all_quotes[-1].ts_init, unit="ns", tz="UTC")
    print(f"Data range: {first_tick_time} to {last_tick_time}")

    # Cap the backtest range at 2 weeks from the first tick (as UNIX nanoseconds);
    # the AUD/USD sample spans about 5 hours, so it runs in full
    start_ns = all_quotes[0].ts_init
    end_ns = dt_to_unix_nanos(first_tick_time + pd.Timedelta(days=14))
    print(f"Backtest range: {first_tick_time} to {first_tick_time + pd.Timedelta(days=14)}")

    # Preview selected data
    selected_quotes = catalog.query_quotes(
        identifiers=[instrument.id.value],
        start=start_ns,
        end=end_ns,
    )
    print(f"Selected ticks for backtest: {len(selected_quotes)}")
    selected_quotes[:2]
else:
    raise ValueError("No ticks found in catalog")

# %% [markdown]
# ## Add venues
#
# `EmaCross` submits equal-sized orders in alternating directions. With `NETTING`,
# each opposite fill closes the open position. The last position can remain open
# if the data ends before the next crossover.

# %%
venue_configs = [
    BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        base_currency=Currency.from_str("USD"),
        starting_balances=["1_000_000 USD"],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.00002"),
            taker_rate=Decimal("0.00002"),
        ),
    ),
]

# %% [markdown]
# ## Add data

# %%
CATALOG_PATH

# %%
data_configs = [
    BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path=CATALOG_PATH),
        instrument_id=instrument.id,
        start_time=start_ns,
        end_time=end_ns,
    ),
]

# %% [markdown]
# ## Configure the backtest
#
# `BacktestRunConfig` centralizes venue and data configuration in one object.

# %%
config = BacktestRunConfig(
    venues=venue_configs,
    data=data_configs,
    engine=BacktestEngineConfig(
        logging=LoggerConfig(stdout_level=LogLevel.ERROR),
    ),
)

# %% [markdown]
# ## Add the strategy
#
# Build the node, then attach a strategy to the run configuration. Here we add
# the built-in `EmaCross` example strategy, which subscribes to the quote ticks
# and trades the crossover of a fast and slow EMA on the mid price. To run your
# own strategy, make it importable and use `node.add_strategy_from_config()`
# with an `ImportableStrategyConfig` instead.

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

# %% [markdown]
# ## Run the backtest
#
# `BacktestNode` processes all data in timestamp order with deterministic
# execution semantics. The architectural patterns (strategies, actors, execution
# algorithms) carry forward to live trading with `LiveNode`.

# %%
results = node.run()
catalog_dir.cleanup()
results
