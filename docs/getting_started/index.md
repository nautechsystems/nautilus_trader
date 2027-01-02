# Getting started

## 1. Install

Set up a Python 3.13-3.15 environment and install the package:

```bash
python -m pip install -U --pre nautilus_trader
python -m pip install numpy pandas
```

PyPI publishes NautilusTrader 2.x as `2.0.0rcN` pre-releases. Include `--pre` until `2.0.0` is
released. Confirm the install with:

```bash
python -c "import nautilus_trader; print(nautilus_trader.__version__)"
```

The quickstart uses NumPy and pandas. The wheel does not install them.
See [Installation](installation) for platform support and
[matching examples to your build](installation#match-examples-to-your-build).
Before upgrading, check [Versioning](versioning.md) for compatibility and deprecation rules.

## 2. Run the quickstart

The [Quickstart](quickstart) runs your first backtest in five minutes using synthetic
data. No downloads, no catalog setup.

The getting-started tutorials all use a simple EMA crossover strategy. This is
deliberate. The trading logic is not the focus. These tutorials teach how the
engine operates: data loading, venue simulation, order lifecycle, and reporting.
The [tutorials](../tutorials/) introduce different strategies (mean reversion,
order book imbalance, grid market making) once the engine mechanics are clear.

## 3. Choose your path

- **Backtesting** - learn the two API levels below, then work through the
  [tutorials](../tutorials/) for strategy pattern walkthroughs.
- **Live trading** - see the
  [Configure a live trading node](../how_to/configure_live_trading.md) how-to
  and [Integrations](../integrations/) for supported venues.
- **Data workflows** - see the [how-to guides](../how_to/) for loading
  external data and setting up the Parquet data catalog.
- **Building adapters** - see the [Developer guide](../developer_guide/).

## Backtesting API levels

The low-level and high-level tutorials on `develop` require a
[matching build](installation#match-examples-to-your-build). The `2.0.0rc12` wheel lacks
`TwapAlgorithm` for the low-level tutorial and `EmaCross` for the high-level tutorial.
The quickstart defines its own Python strategy and needs neither class.

NautilusTrader provides two API levels for backtesting:

| API level                             | Entry point      | Best for                                                              |
| :------------------------------------ | :--------------- | :-------------------------------------------------------------------- |
| [Low-level API](backtest_low_level)   | `BacktestEngine` | Direct component access, library development                          |
| [High-level API](backtest_high_level) | `BacktestNode`   | Production workflows, easier transition to live trading (recommended) |

The high-level API requires a Parquet-based data catalog. The low-level API works with
in-memory data but has no live-trading path.

:::warning[One node per process]
Running multiple `BacktestNode` or `LiveNode` instances concurrently in the same
process is not supported due to global singleton state. Sequential execution with
proper disposal between runs is supported. The `LiveNode` construction guard
applies across all threads. Before building a replacement, drop the previous
node or release all Python references to it on its owning thread.

See [Processes and threads](../concepts/architecture.md#processes-and-threads) for
details.
:::

See the [Backtesting](../concepts/backtesting/) concept guide for help choosing an
API level.

## Examples in the repository

The online documentation shows a subset of examples. For the full set, see the
repository on GitHub:

| Directory                                                                                               | Contains                                              |
| :------------------------------------------------------------------------------------------------------ | :---------------------------------------------------- |
| [examples/](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples)                    | Runnable Python examples organized by environment     |
| [docs/tutorials/](../tutorials/)                                                                        | Tutorials demonstrating common workflows              |
| [docs/concepts/](../concepts/)                                                                          | Concept guides with illustrative code snippets        |
| [python/tests/unit/](https://github.com/nautechsystems/nautilus_trader/tree/develop/python/tests/unit/) | Unit tests covering core functionality and edge cases |

## Running in Docker

A self-contained dockerized Jupyter notebook server provides the fastest way to try
NautilusTrader with no local setup. Deleting the container deletes any data.

```bash
# Pull the nightly image for your platform
docker pull ghcr.io/nautechsystems/jupyterlab:nightly

# Run the container
docker run -p 127.0.0.1:8888:8888 ghcr.io/nautechsystems/jupyterlab:nightly
```

Then open <http://localhost:8888> in your browser.

:::warning
Examples use `LoggerConfig(stdout_level=LogLevel.ERROR)` because Nautilus logging exceeds
Jupyter's stdout rate limit, causing notebooks to hang at lower log levels.
:::
