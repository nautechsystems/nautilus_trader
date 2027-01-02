# Tutorials

These tutorials give step-by-step instructions for NautilusTrader features and workflows.

:::info
The [tutorials directory](https://github.com/nautechsystems/nautilus_trader/tree/develop/docs/tutorials)
includes Python backtests in Jupytext percent format. Run them as scripts or open them as notebooks
with Jupytext.
[Match the examples to your build](../getting_started/installation.md#match-examples-to-your-build).
Rust tutorials use the commands shown on their pages.
:::

:::note

- **Latest**: docs built from the `master` branch for stable releases.
  See <https://nautilustrader.io/docs/latest/tutorials/>.
- **Nightly**: docs built from the `develop` branch for experimental features.
  See <https://nautilustrader.io/docs/nightly/tutorials/>.

:::

## Recommended order

If you are new to NautilusTrader, complete these tutorials in order:

1. [Quickstart](../getting_started/quickstart): Run your first backtest in five minutes with synthetic data.
1. [Backtest (Low-Level API)](../getting_started/backtest_low_level): Use `BacktestEngine` directly
   with real market data and execution algorithms.
1. [Backtest (High-Level API)](../getting_started/backtest_high_level): Run config-driven backtests
   with `BacktestNode` and the Parquet data catalog.
1. [Loading External Data][loading_external_data]: Load CSV or other external data into the
   `ParquetDataCatalog` (how-to guide).
1. [Backtest with FX Bar Data][backtest_fx_bars]: Backtest FX bars with rollover interest simulation.
1. Select a topic-specific tutorial below.

## Backtesting

| Tutorial                                                                                    | Description                                      | Language     | Data requirement          |
| :------------------------------------------------------------------------------------------ | :----------------------------------------------- | :----------- | :------------------------ |
| [Backtest with FX Bar Data][backtest_fx_bars]                                               | EMA cross on FX bars with rollover simulation.   | Python       | Sample                    |
| [Backtest with Order Book Depth Data (Binance)][backtest_orderbook_binance]                 | Order book imbalance strategy on depth data.     | Python       | Sample or user-provided   |
| [Backtest with Order Book Depth Data (Bybit)][backtest_orderbook_bybit]                     | Order book imbalance strategy on depth data.     | Python       | Sample or user-provided   |
| [Backtest with Equity Perpetual Order Book Data (CoinAPI)](backtest_orderbook_coinapi)      | Order book imbalance on Lighter's ANT perpetual. | Rust, Python | CoinAPI Flat Files key    |
| [Backtest with Polymarket Order Book Data (FinFeed)](backtest_orderbook_finfeed)            | Order book imbalance on Bitcoin No shares.       | Rust, Python | FinFeed historical key    |
| [Replay Kalshi NFL Trades (FinFeed)](backtest_kalshi_nfl_finfeed.md)                        | EMA crossover signals on NFL trades.             | Python       | FinFeed historical key    |
| [Model Market Impact with Measured Data (Aperiodic)](backtest_measured_impact_aperiodic.md) | Size-dependent fills on the TSLAUSDT perpetual.  | Python       | Aperiodic key (Free plan) |
| [Detect NVDA News Bursts (GridNews)](nvda_news_burst_gridnews.md)                           | News bursts and price moves, then live.          | Python       | GridNews key              |
| [Book Imbalance Backtest (Betfair)](backtest_book_imbalance_betfair)                        | Book imbalance strategy on Betfair L2 data.      | Rust         | Sample or user-provided   |

## Data workflows

For task-oriented data recipes, see the [how-to guides](../how_to/):

| Guide                                                 | Description                                       | Language | Data requirement  |
| :---------------------------------------------------- | :------------------------------------------------ | :------- | :---------------- |
| [Loading External Data][loading_external_data]        | Load external data into the `ParquetDataCatalog`. | Python   | User-provided     |
| [Data Catalog with Databento][data_catalog_databento] | Set up a catalog with Databento schemas.          | Python   | Databento API key |

## Strategy patterns

| Tutorial                                                                                           | Description                                          | Language     | Data requirement    |
| :------------------------------------------------------------------------------------------------- | :--------------------------------------------------- | :----------- | :------------------ |
| [Mean Reversion with Proxy FX Data (AX Exchange)](fx_mean_reversion_ax)                            | Bollinger Band mean reversion on EURUSD-PERP.        | Python       | TrueFX proxy        |
| [Gold Perpetual Book Imbalance with Proxy Futures Data (AX Exchange)](gold_book_imbalance_ax)      | Order book imbalance on XAU-PERP.                    | Python       | Databento API key   |
| [On-Chain Grid Market Making with Short-Term Orders (dYdX)](grid_market_maker_dydx)                | dYdX v4 grid. Mainnet orders by default.             | Rust         | Funded account      |
| [Composite Market Making on Lighter RWA with Databento US Equities NVDA](lighter_rwa_composite_mm) | Signal-skewed MM on NVDA-PERP.                       | Rust, Python | Databento + Lighter |
| [Hurst/VPIN Directional Strategy (Kraken Futures)](hurst_vpin_kraken)                              | Regime-filtered informed-flow strategy on PF_XBTUSD. | Rust         | Tardis.dev          |

## Options

| Tutorial                                                                | Description                                     | Language | Data requirement |
| :---------------------------------------------------------------------- | :---------------------------------------------- | :------- | :--------------- |
| [Options Data and Greeks (Bybit)](options_data_bybit)                   | Stream Greeks and option chain snapshots.       | Rust     | Live API         |
| [Delta-Neutral Options Strategy](delta_neutral_options)                 | Select options and test a hedge on four venues. | Rust     | Testnet or demo  |
| [Delta-Neutral Options Strategy (Bybit)](delta_neutral_options_bybit)   | Price BTC options in implied volatility.        | Rust     | Public testnet   |
| [Delta-Neutral Options Strategy (Derive)](delta_neutral_options_derive) | Price ETH options in USDC with sparse quotes.   | Rust     | Public testnet   |

[backtest_fx_bars]: https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/tutorials/backtest_fx_bars.py
[backtest_orderbook_binance]: https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/tutorials/backtest_orderbook_binance.py
[backtest_orderbook_bybit]: https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/tutorials/backtest_orderbook_bybit.py
[loading_external_data]: https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/how_to/loading_external_data.py
[data_catalog_databento]: https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/how_to/data_catalog_databento.py
