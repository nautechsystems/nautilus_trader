# How-to Guides

Goal-oriented recipes for common tasks. Each guide assumes familiarity with
Nautilus concepts and focuses on achieving a specific outcome.

New to Nautilus? Start with the [getting started](../getting_started/)
path and [tutorials](../tutorials/) first.

## Data workflows

| Guide                                                           | Description                                  |
| :-------------------------------------------------------------- | :------------------------------------------- |
| [Loading External Data][loading_external_data]                  | Load CSV data into the Parquet data catalog. |
| [Data Catalog with Databento][data_catalog_databento]           | Set up a catalog with Databento market data. |
| [Migrate a Parquet catalog](migrate_parquet_catalog.md)         | Convert an existing catalog to v2 schemas.   |
| [Stream Data Into a Parquet Catalog](stream_parquet_catalog.md) | Stage and promote live or backtest records.  |

## Live trading

| Guide                                                   | Description                                          |
| :------------------------------------------------------ | :--------------------------------------------------- |
| [Configure a Live Trading Node](configure_live_trading) | Set up LiveNodeConfig, execution engine, and venues. |
| [Get Started with Lighter](get_started_lighter)         | Start Lighter from Rust or Python.                   |

## Rust

| Guide                                            | Description                                         |
| :----------------------------------------------- | :-------------------------------------------------- |
| [Write an Actor (Rust)](write_rust_actor)        | Build a data actor with subscriptions and handlers. |
| [Write a Strategy (Rust)](write_rust_strategy)   | Build a strategy with order management.             |
| [Run a Backtest (Rust)](run_rust_backtest)       | Use BacktestEngine or BacktestNode with a catalog.  |
| [Run Live Trading (Rust)](run_rust_live_trading) | Connect to a venue with LiveNode.                   |

[loading_external_data]: https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/how_to/loading_external_data.py
[data_catalog_databento]: https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/how_to/data_catalog_databento.py
