# %% [markdown]
# # Backtest with Order Book Depth Data (Bybit)
#
# Replay Bybit `ob500` order book deltas through `BacktestNode` and run the
# `OrderBookImbalance` strategy. Same shape as the
# [Binance variant](https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/tutorials/backtest_orderbook_binance.py),
# different loader and different instrument.
#
# [View source on GitHub](https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/tutorials/backtest_orderbook_bybit.py).

# %% [markdown]
# ## Introduction
#
# Bybit publishes a single per-symbol L2 deltas archive at depth 500. The
# tutorial reads the daily ZIP into a DataFrame. The strategy is the same
# `OrderBookImbalance` as in the Binance tutorial: when the smaller side of
# the BBO drops below
# `trigger_imbalance_ratio` of the larger, fire a single FOK limit order
# against the thinner side: a buy at the best ask when bids are larger,
# otherwise a sell at the best bid.
#
# `OrderBookImbalance` is a teaching strategy and has no edge.
#
# ```mermaid
# flowchart LR
#     subgraph Inputs ["Data engine"]
#         Z["ob500 ZIP archive"]
#     end
#
#     subgraph Engine ["BacktestEngine"]
#         L["load_bybit_order_book_deltas"]
#         W["deltas_from_frame"]
#         B["Per-instrument OrderBook"]
#         C["Cache.order_book"]
#     end
#
#     subgraph Strategy ["OrderBookImbalance"]
#         R{{"larger > trigger_min_size<br/>AND smaller/larger < ratio<br/>AND cooldown elapsed"}}
#         D{{"bid_size > ask_size?"}}
#         BUY["Submit FOK BUY at best ask"]
#         SELL["Submit FOK SELL at best bid"]
#     end
#
#     Z --> L --> W --> B --> C
#     C --> R
#     R -->|yes| D
#     D -->|yes| BUY
#     D -->|no| SELL
# ```

# %% [markdown]
# ## Prerequisites
#
# - Python 3.13-3.15
# - A [matching NautilusTrader build](../getting_started/installation.md#match-examples-to-your-build)
#   that exports `OrderBookImbalance` from `nautilus_trader.trading`. The `2.0.0rc12` wheel lacks this class.
# - pandas (`pip install pandas`). The wheel declares no runtime dependencies.
# - The sibling
#   [`orderbook_data.py`](https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/tutorials/orderbook_data.py)
#   file. Keep it next to this tutorial when downloading or converting it
#   with Jupytext.
# - Optionally, a daily Bybit `ob500` ZIP, e.g.
#   [`2024-12-01_XRPUSDT_ob500.data.zip`](https://quote-saver.bycsi.com/orderbook/linear/XRPUSDT/2024-12-01_XRPUSDT_ob500.data.zip)
#   (~377 MB) from Bybit's data CDN. Without one the tutorial falls back to a
#   50-message sample of that archive from the NautilusTrader test data,
#   downloaded from GitHub on first run outside a source checkout. The sample
#   runs end to end over a few seconds of the book.

# %%
import os
from decimal import Decimal
from pathlib import Path
from tempfile import TemporaryDirectory

import pandas as pd
from nautilus_trader.backtest import BacktestNode
from nautilus_trader.common import LogLevel
from nautilus_trader.config import (
    BacktestDataConfig,
    BacktestEngineConfig,
    BacktestRunConfig,
    BacktestVenueConfig,
    DataCatalogConfig,
    DataEngineConfig,
    LoggerConfig,
)
from nautilus_trader.core.datetime import dt_to_unix_nanos
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.model import (
    AccountType,
    BookType,
    CryptoPerpetual,
    Currency,
    InstrumentId,
    NautilusDataType,
    OmsType,
    Price,
    Quantity,
    Symbol,
    Venue,
)
from nautilus_trader.persistence import ParquetDataCatalog
from nautilus_trader.trading import OrderBookImbalance
from nautilus_trader.trading import OrderBookImbalanceConfig

from orderbook_data import (
    deltas_from_frame,
    load_bybit_order_book_deltas,
    sample_data_path,
)

# %% [markdown]
# ## Loading data
#
# Place the daily archive under `NAUTILUS_DATA_DIR/Bybit/` (default
# `~/Downloads/Data/Bybit/`). If the file is missing, the tutorial reads
# the test data sample.

# %%
DATA_DIR = Path(os.environ.get("NAUTILUS_DATA_DIR", "~/Downloads/Data")).expanduser() / "Bybit"

# %%
path_update = DATA_DIR / "2024-12-01_XRPUSDT_ob500.data.zip"
if not path_update.is_file():
    path_update = sample_data_path("bybit/xrpusdt-ob500.data.zip")

path_update

# %%
# Read the first 1M deltas; the full file is larger.
nrows = 1_000_000
df_raw = load_bybit_order_book_deltas(path_update, nrows=nrows)
df_raw.head()

# %% [markdown]
# ### Build current model objects

# %%
XRPUSDT_BYBIT = CryptoPerpetual(
    instrument_id=InstrumentId(Symbol("XRPUSDT-LINEAR"), Venue("BYBIT")),
    raw_symbol=Symbol("XRPUSDT"),
    base_currency=Currency.from_str("XRP"),
    quote_currency=Currency.from_str("USDT"),
    settlement_currency=Currency.from_str("USDT"),
    is_inverse=False,
    price_precision=4,
    size_precision=0,
    price_increment=Price(0.0001, precision=4),
    size_increment=Quantity(1, precision=0),
    ts_event=0,
    ts_init=0,
)

deltas = deltas_from_frame(df_raw, XRPUSDT_BYBIT)
deltas.sort(key=lambda x: x.ts_init)
deltas[:10]

# %% [markdown]
# ### Set up the data catalog
#
# Write the instrument and deltas to a temporary Parquet catalog so
# `BacktestNode` can load them by time range. Keep the directory until
# the reports are ready.

# %%
catalog_dir = TemporaryDirectory()
CATALOG_PATH = catalog_dir.name
catalog = ParquetDataCatalog(CATALOG_PATH)

# %%
catalog.write_instruments([XRPUSDT_BYBIT])
catalog.write_order_book_deltas(deltas)

# %%
catalog.instruments()

# %%
start = dt_to_unix_nanos(pd.Timestamp("2024-11-30", tz="UTC"))
end = dt_to_unix_nanos(pd.Timestamp("2024-12-04", tz="UTC"))

deltas = catalog.query_order_book_deltas(
    identifiers=[str(XRPUSDT_BYBIT.id)],
    start=start,
    end=end,
)
print(len(deltas))
deltas[:10]

# %% [markdown]
# ## Configure the backtest
#
# This replay contains only book deltas. Enable `emit_quotes_from_book` so
# the risk engine has a price for the market order that the strategy sends
# on stop if a position remains open.

# %%
instrument = catalog.instruments()[0]
book_type = BookType.L2_MBP

data_configs = [
    BacktestDataConfig(
        catalog=DataCatalogConfig(path=CATALOG_PATH),
        data_type=NautilusDataType.OrderBookDelta,
        instrument_id=instrument.id,
    ),
]

venues_configs = [
    BacktestVenueConfig(
        name="BYBIT",
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        base_currency=None,
        starting_balances=["200000 XRP", "100000 USDT"],
        book_type=book_type,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.0002"),
            taker_rate=Decimal("0.00055"),
        ),
    ),
]

strategy_config = OrderBookImbalanceConfig(
    instrument_id=instrument.id,
    book_type=book_type,
    max_trade_size=Quantity.from_str("1"),
    min_seconds_between_triggers=1.0,
)

config = BacktestRunConfig(
    engine=BacktestEngineConfig(
        data_engine=DataEngineConfig(emit_quotes_from_book=True),
        logging=LoggerConfig(stdout_level=LogLevel.ERROR),
    ),
    data=data_configs,
    venues=venues_configs,
    dispose_on_completion=False,
)

config

# %% [markdown]
# ## Run the backtest

# %%
node = BacktestNode(configs=[config])
node.build()
node.add_strategy(config.id, OrderBookImbalance(strategy_config))

result = node.run()

# %%
result

# %%
node.generate_order_fills_report(config.id)

# %%
node.generate_positions_report(config.id)

# %%
node.generate_account_report(config.id, venue=Venue("BYBIT"))

# %%
node.dispose()
catalog_dir.cleanup()

# %% [markdown]
# ## What the run produces
#
# The test data sample replays 3,967 deltas in 50 book updates. Two FOK limit
# orders each buy 1 XRP. On stop, a market order sells 2 XRP, leaving the
# position flat.
#
# The figures below show a recorded run with the first million deltas
# from the full-day `ob500` archive. The archive can start just before
# midnight UTC. In this run the strategy submits 43 FOK orders in roughly
# the first minute. Figure 1 includes the closing fill after the last
# sample in Figure 4, which ends about 6 XRP short. Newly rendered plots
# include only FOK fills. Check the positions report for the final position
# after shutdown.
#
# ![Top of book during the active minute with FOK fills](./assets/backtest_orderbook_bybit/panel_a_top_book.png)
#
# **Figure 1.** *XRPUSDT mid, best bid, and best ask during the trigger
# window. Triangles are entries (up = long, down = short), crosses are
# closing fills.*
#
# ![Imbalance ratio distribution](./assets/backtest_orderbook_bybit/panel_b_imbalance_dist.png)
#
# **Figure 2.** *`smaller / larger` BBO size ratio across all sampled
# top-of-book snapshots, with the 0.20 trigger threshold marked.*
#
# ![Top of book size and mid](./assets/backtest_orderbook_bybit/panel_c_size_landscape.png)
#
# **Figure 3.** *Mid price (top) and best bid/ask size in XRP (bottom)
# across the active window.*
#
# ![Net XRP position trajectory](./assets/backtest_orderbook_bybit/panel_d_position.png)
#
# **Figure 4.** *Cumulative signed XRP position across the FOK fill
# sequence. Each marker is a fill: blue is a buy, orange is a sell.*

# %% [markdown]
# ### Regenerate the panels
#
# A self-contained renderer re-runs the backtest with a sampling actor that
# captures top of book once per second, then writes PNG panels to the asset
# directory using the shared `nautilus_dark` tearsheet theme.
# To keep the recorded figures, set `OUT` in the renderer to a separate
# existing directory, such as `Path.home() / "bybit-panels"`, before running it.
#
# After building NautilusTrader from source, run these commands from the repository root:
#
# ```bash
# make sync
# NAUTILUS_DATA_DIR=test_data/local \
#     uv run --project python --no-sync \
#         python docs/tutorials/assets/backtest_orderbook_bybit/render_panels.py
# ```

# %% [markdown]
# ## Next steps
#
# - **Tighter trigger**. Drop `trigger_imbalance_ratio` to 0.10 to require a
#   ten-to-one lean.
# - **Longer window**. Set `nrows` to 10 or 20 million deltas. The replay
#   duration depends on the rate of book updates. With the daily archive
#   in place, set `nrows = None` to replay the full day.
# - **Cross-venue replay**. Run the same strategy in two engines (one Bybit,
#   one Binance) and compare imbalance distributions.
