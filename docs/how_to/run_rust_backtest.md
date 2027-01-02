# Run a Backtest (Rust)

Nautilus provides two Rust APIs for backtesting: `BacktestEngine`
(low-level) and `BacktestNode` (high-level with catalog streaming). This
guide covers both.

Both examples use `OmsType::Hedging` to match the runnable programs. `EmaCross` submits alternating
buy and sell orders without specifying a position ID, so opposite fills open separate positions.
Use `OmsType::Netting` if you want equal-sized opposite fills to close the position.

For background on backtesting concepts, fill models, and matching engine
behavior, see the [Backtesting](../concepts/backtesting/) concept guide.
For project setup and feature flags, see the
[Rust](../concepts/rust.md#project-setup) concept guide.

## Dependencies

Add the following to your `Cargo.toml`. The `streaming` and
`nautilus-persistence` entries are only needed for the high-level
`BacktestNode` API.

```toml
[dependencies]
nautilus-backtest = { version = "0.71", features = ["streaming"] }
nautilus-execution = "0.71"
nautilus-model = { version = "0.71", features = ["test-support"] }
nautilus-persistence = "0.71"
nautilus-trading = { version = "0.71", features = ["examples"] }

anyhow = "1"
tempfile = "3"
```

If you only need the low-level `BacktestEngine`, drop `streaming`,
`nautilus-persistence` and `tempfile`.

## BacktestEngine (low-level API)

The low-level API gives direct control: you build the engine, add venues and
instruments, load data in memory, register strategies, and run.

### 1. Create the engine

```rust
use nautilus_backtest::{config::BacktestEngineConfig, engine::BacktestEngine};

let mut engine = BacktestEngine::new(BacktestEngineConfig::default())?;
```

### 2. Add a venue

`SimulatedVenueConfig` uses a `bon::Builder`: only required fields must be set,
every other setting falls back to a documented default. `build()` validates the
configuration and returns a `ConfigResult`, so propagate or unwrap it.

```rust
use nautilus_backtest::config::SimulatedVenueConfig;
use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
use nautilus_model::{
    enums::{AccountType, BookType, OmsType},
    identifiers::Venue,
    types::Money,
};

engine.add_venue(
    SimulatedVenueConfig::builder()
        .venue(Venue::from("SIM"))
        .oms_type(OmsType::Hedging)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USD")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()?,
)?;
```

Override any default by chaining setters, e.g. `.reject_stop_orders(false)` or
`.allow_cash_borrowing(true)`.

### 3. Add instruments and data

Copy both `quote` and `generate_quotes` from
[`engine_ema_cross.rs` for 0.71.0](https://github.com/nautechsystems/nautilus_trader/blob/v2.0.0rc12/crates/backtest/examples/engine_ema_cross.rs).
The generator calls `quote` to build each element of its `Vec<Data>`. To use your own typed
quotes, wrap each tick in `Data::Quote`.

```rust
use nautilus_model::{
    data::{Data, QuoteTick},
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
    types::{Price, Quantity},
};

let instrument = InstrumentAny::CurrencyPair(audusd_sim());
let instrument_id = instrument.id();
engine.add_instrument(&instrument)?;

let data = generate_quotes(instrument_id);
engine.add_data(data, None, true, true)?;
```

### 4. Register a strategy and run

```rust
use nautilus_trading::examples::strategies::EmaCross;

let strategy = EmaCross::new(
    instrument_id,
    Quantity::from("100000"),
    10, // fast EMA period
    20, // slow EMA period
);

engine.add_strategy(strategy)?;
engine.run(None, None, None, false)?;
```

### Run the full example

```bash
cargo run -p nautilus-backtest --features examples --example engine-ema-cross
```

Source:
[`crates/backtest/examples/engine_ema_cross.rs`](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/backtest/examples/engine_ema_cross.rs)

## BacktestNode (high-level API)

The high-level API loads data from a `ParquetDataCatalog` and streams in
configurable chunk sizes. Requires the `streaming` feature on
`nautilus-backtest`.

### 1. Write data to a catalog

Copy the `generate_quotes` function from
[`node_ema_cross.rs` for 0.71.0](https://github.com/nautechsystems/nautilus_trader/blob/v2.0.0rc12/crates/backtest/examples/node_ema_cross.rs).
It returns `Vec<QuoteTick>` for the typed catalog writer.

```rust
use anyhow::Context;
use nautilus_model::{
    data::QuoteTick,
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
    types::{Price, Quantity},
};
use nautilus_persistence::backend::parquet::catalog::ParquetDataCatalog;
use tempfile::TempDir;

let instrument = InstrumentAny::CurrencyPair(audusd_sim());
let instrument_id = instrument.id();
let quotes = generate_quotes(instrument_id);

let temp_dir = TempDir::new()?;
let catalog_path = temp_dir.path().to_str()
    .context("temp dir path is not valid UTF-8")?
    .to_string();
let catalog = ParquetDataCatalog::builder().uri(temp_dir.path()).build()?;

catalog.write_instruments(vec![instrument])?;
catalog.write_to_parquet(&quotes, None, None, None)?;
```

### 2. Configure the run

`BacktestVenueConfig` requires an explicit fee model. This example uses zero fees.

```rust
use nautilus_backtest::config::{BacktestDataConfig, BacktestRunConfig, BacktestVenueConfig};
use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
use nautilus_model::{
    data::NautilusDataType,
    enums::{AccountType, BookType, OmsType},
};
use nautilus_persistence::config::DataCatalogConfig;

let venue_config = BacktestVenueConfig::builder()
    .name("SIM")
    .oms_type(OmsType::Hedging)
    .account_type(AccountType::Margin)
    .book_type(BookType::L1_MBP)
    .starting_balances(vec!["1_000_000 USD".to_string()])
    .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()))
    .build()?;

let data_config = BacktestDataConfig::builder()
    .data_type(NautilusDataType::QuoteTick)
    .catalog(DataCatalogConfig::new(catalog_path, None, None))
    .instrument_id(instrument_id)
    .build()?;

let run_config = BacktestRunConfig::builder()
    .id("ema-cross-run".to_string())
    .venues(vec![venue_config])
    .data(vec![data_config])
    .chunk_size(100)
    .build()?;
```

### 3. Build, add strategies, and run

```rust
use nautilus_backtest::node::BacktestNode;
use nautilus_trading::examples::strategies::EmaCross;

let mut node = BacktestNode::new(vec![run_config])?;
node.build()?;

let engine = node.get_engine_mut("ema-cross-run")
    .context("engine not found for run config ID")?;
let strategy = EmaCross::new(
    instrument_id,
    Quantity::from("100000"),
    10,
    20,
);
engine.add_strategy(strategy)?;

node.run()?;
```

### Run the full example

```bash
cargo run -p nautilus-backtest --features examples,streaming --example node-ema-cross
```

Source:
[`crates/backtest/examples/node_ema_cross.rs`](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/backtest/examples/node_ema_cross.rs)
