# %% [markdown]
# # Data Catalog with Databento
#
# Set up a Nautilus Parquet data catalog with market data from Databento. The
# catalog provides efficient storage and querying for backtests and research.
#
# [View source on GitHub](https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/how_to/data_catalog_databento.py).

# %% [markdown]
# ## Prerequisites
#
# - Python 3.13-3.15 and [NautilusTrader 2.x](../getting_started/installation.md#from-pypi).
# - [databento](https://pypi.org/project/databento/) Python client library (`pip install databento`)
# - [Databento](https://databento.com) account with API key set as `DATABENTO_API_KEY`
# - NautilusTrader's [publishers.json](https://raw.githubusercontent.com/nautechsystems/nautilus_trader/develop/crates/adapters/databento/publishers.json)
#   saved in the working directory. The loader uses it to map publisher IDs to venues.

# %% [markdown]
# ## Request data
#
# Initialize a Databento historical client. The client reads your API key from
# the `DATABENTO_API_KEY` environment variable by default.

# %%
from pathlib import Path
from tempfile import mkdtemp

import databento as db
from databento import DBNStore

from nautilus_trader.adapters.databento import DatabentoDataLoader
from nautilus_trader.model import InstrumentId
from nautilus_trader.persistence import ParquetDataCatalog


loader = DatabentoDataLoader(publishers_filepath="publishers.json")
client = db.Historical()


# %% [markdown]
# Historical streaming can incur charges on each download, including repeated requests.
# Only download missing files and save responses as zstd-compressed DBN for reuse. Before
# running each download cell, review the estimate in US dollars from
# [`metadata.get_cost`](https://databento.com/docs/api-historical/metadata/metadata-get-cost?lang=python).
#
# The first request uses the market-by-price data with 10 levels (MBP-10) from the
# [Databento trading signals example](https://databento.com/blog/hft-sklearn-python).
# It requests the raw contract `ESZ3`, which `ES.n.0` resolves to in this window.
#
# If you already downloaded `databento/es-front-glbx-mbp10.dbn.zst` with this guide,
# set `depth_path` to that file before running the cost and download cells. When
# decoding it, use the explicit `ESZ23.GLBX` instrument ID in option 2 below.

# %%
DATABENTO_DATA_DIR = Path("databento")
DATABENTO_DATA_DIR.mkdir(exist_ok=True)

depth_path = DATABENTO_DATA_DIR / "esz3-glbx-mbp10.dbn.zst"

depth_request = {
    "dataset": "GLBX.MDP3",
    "symbols": ["ESZ3"],
    "stype_in": "raw_symbol",
    "schema": "mbp-10",
    "start": "2023-12-06T14:30:00",
    "end": "2023-12-06T20:30:00",
}

# %%
if not depth_path.exists():
    print(f"Estimated Databento cost (USD): {client.metadata.get_cost(**depth_request)}")

# %% [markdown]
# If the estimate is acceptable, run this cell to save the response to disk.

# %%
if not depth_path.exists():
    client.timeseries.get_range(**depth_request, path=depth_path)

# %% [markdown]
# Read the data from disk and preview it as a pandas DataFrame.

# %%
data = DBNStore.from_file(depth_path)

df = data.to_df()
df

# %% [markdown]
# ## Write to data catalog
#
# Each run creates a new `databento-catalog-*` directory under the working directory.
# Use the printed path to reopen that catalog for later queries.


# %%
catalog_path = mkdtemp(prefix="databento-catalog-", dir=Path.cwd())
print(f"Catalog: {catalog_path}")
catalog = ParquetDataCatalog(catalog_path)

# %% [markdown]
# Use `DatabentoDataLoader` to decode the DBN files. For research without instrument
# definitions, `price_precision=9` preserves the full precision of DBN prices.
#
# For backtesting, [load the matching instrument definitions](../integrations/databento.md#loading-dbn-data)
# before decoding market data. Omit `price_precision` from `load_order_book_depth()`
# and `load_trades()` so the loader uses the instruments' precision. Write the definitions
# to the same catalog as the market data.
#
# To skip symbology mapping for a single-instrument file, supply its `instrument_id`
# in Nautilus `symbol.venue` format. For data across a rollover, request each underlying
# raw contract separately. Decode each file and call `write_order_book_depths()` once per
# contract to keep the instrument IDs distinct.

# %%
# Option 1 (recommended): Let the loader infer the instrument ID from DBN metadata
depth = loader.load_order_book_depth(filepath=depth_path, price_precision=9)

# Option 2: Explicitly specify a valid Nautilus instrument ID (symbol.venue format)
# instrument_id = InstrumentId.from_str("ESZ23.GLBX")  # Loader defaults to a two-digit futures year
# depth = loader.load_order_book_depth(
#     filepath=depth_path,
#     instrument_id=instrument_id,
#     price_precision=9,
# )

# %%
catalog.write_order_book_depths(depth)

# %%
# Test reading from catalog
depths = catalog.query_order_book_depths()
len(depths)

# %% [markdown]
# ## Preparing a month of AAPL trades

# %% [markdown]
# Request AAPL trades on Nasdaq from January 1 through January 31, 2024 (UTC).
# The end date is exclusive. The `trades` schema loads as Nautilus `TradeTick` objects.

# %%
trades_path = DATABENTO_DATA_DIR / "aapl-xnas-202401.trades.dbn.zst"

trades_request = {
    "dataset": "XNAS.ITCH",
    "symbols": ["AAPL"],
    "schema": "trades",
    "start": "2024-01-01",
    "end": "2024-02-01",
}

if not trades_path.exists():
    print(f"Estimated Databento cost (USD): {client.metadata.get_cost(**trades_request)}")

# %% [markdown]
# If the estimate is acceptable, run this cell to save the trades to disk.

# %%
if not trades_path.exists():
    client.timeseries.get_range(**trades_request, path=trades_path)

# %% [markdown]
# Read the trades from disk and preview them as a pandas DataFrame.

# %%
data = DBNStore.from_file(trades_path)

df = data.to_df()
df

# %% [markdown]
# We'll use an `InstrumentId` of `"AAPL.XNAS"`, where XNAS is the ISO 10383 MIC (Market Identifier Code) for the Nasdaq venue.
#
# Passing an `instrument_id` speeds up loading by skipping symbology mapping.

# %%
instrument_id = InstrumentId.from_str("AAPL.XNAS")

trades = loader.load_trades(
    filepath=trades_path,
    instrument_id=instrument_id,
    price_precision=9,
)

# %% [markdown]
# The raw download covers one month. For smaller downloads, request a day per file.

# %%
# Write data to catalog
catalog.write_trades(trades)

# %%
trades = catalog.query_trades(identifiers=[str(instrument_id)])

# %%
len(trades)
