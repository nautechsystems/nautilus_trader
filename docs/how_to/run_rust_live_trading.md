# Run Live Trading (Rust)

The `LiveNode` connects to real venues and data sources through adapter clients. This guide
walks through a complete live trading setup using OKX as an example.

For the node lifecycle, see [Live trading](../concepts/live.md). For command outcomes, see
[Execution policies](../concepts/execution/policies.md#command-outcomes). For state recovery, see
[Execution reconciliation](../concepts/execution/reconciliation.md). For project setup and feature flags,
see the [Rust](../concepts/rust.md#project-setup) concept guide.

## Dependencies

Add the live crate, your venue adapter, and supporting crates to
`Cargo.toml`:

```toml
[dependencies]
nautilus-common = "0.71"
nautilus-live = "0.71"
nautilus-model = "0.71"
nautilus-okx = "0.71"
nautilus-trading = { version = "0.71", features = ["examples"] }

anyhow = "1"
dotenvy = "0.15"
log = "0.4"
tokio = { version = "1", features = ["full"] }
```

## Build the node

The `LiveNode` uses a builder pattern. Add data and execution client
factories for your venue, configure logging, and build.

:::warning[The strategy submits orders]
This example selects OKX demo trading on both clients. Set [demo credentials](#environment-variables)
before starting the node. The adapter defaults to live trading if you omit the environment.
Confirm the account and environment before running this node.
:::

```rust
use log::LevelFilter;
use nautilus_common::{enums::Environment, logging::logger::LoggerConfig};
use nautilus_live::node::LiveNode;
use nautilus_model::identifiers::{AccountId, TraderId};
use nautilus_okx::{
    common::enums::{OKXEnvironment, OKXInstrumentType},
    config::{OKXDataClientConfig, OKXExecutionClientConfig},
    factories::{OKXDataClientFactory, OKXExecutionClientFactory},
};

let trader_id = TraderId::from("TESTER-001");
let account_id = AccountId::from("OKX-001");

let data_config = OKXDataClientConfig::builder()
    .environment(OKXEnvironment::Demo)
    .instrument_types(vec![OKXInstrumentType::Swap])
    .build();

let exec_config = OKXExecutionClientConfig::builder()
    .account_id(account_id)
    .environment(OKXEnvironment::Demo)
    .instrument_types(vec![OKXInstrumentType::Swap])
    .build();

let log_config = LoggerConfig {
    stdout_level: LevelFilter::Info,
    ..Default::default()
};

let mut node = LiveNode::builder(trader_id, Environment::Live)?
    .with_name("MY-NODE-001".to_string())
    .with_logging(log_config)
    .add_data_client(
        None,
        Box::new(OKXDataClientFactory::new()),
        Box::new(data_config),
    )?
    .add_exec_client(
        None,
        Box::new(OKXExecutionClientFactory::new()),
        Box::new(exec_config),
    )?
    .with_delay_post_stop_secs(5)
    .build()?;
```

## Add strategies and run

Leave `expire_time_secs` unset. Setting it selects GTD, which the OKX adapter rejects.
The grid uses GTC limit orders that can remain open until filled or canceled. On stop, the
strategy requests cancellation and position closure. Check the account after shutdown.

```rust
use nautilus_model::{identifiers::InstrumentId, types::Quantity};
use nautilus_trading::examples::strategies::{
    GridMarketMaker, GridMarketMakerConfig,
};

let mut config = GridMarketMakerConfig::builder()
    .instrument_id(InstrumentId::from("ETH-USDT-SWAP.OKX"))
    .max_position(Quantity::from("0.10"))
    .num_levels(3)
    .grid_step_bps(100)
    .skew_factor(0.5)
    .requote_threshold_bps(10)
    .on_cancel_resubmit(true)
    .build();

// OKX rejects hyphens in client order IDs
config.base.use_hyphens_in_client_order_ids = false;

let strategy = GridMarketMaker::new(config);

node.add_strategy(strategy)?;
let result = node.run().await;
let cleanup = node.try_dispose();
if let (Err(_), Err(e)) = (&result, &cleanup) {
    eprintln!("LiveNode disposal also failed: {e:#}");
}
result?;
cleanup?;
```

The node runs until interrupted (Ctrl+C) or shut down programmatically.

## Environment variables

OKX reads API credentials from environment variables. Use a `.env` file
with `dotenvy` or set them in your shell:

```bash
export OKX_API_KEY="your_api_key"
export OKX_API_SECRET="your_api_secret"
export OKX_API_PASSPHRASE="your_passphrase"
```

Use OKX demo credentials with `OKXEnvironment::Demo`. For live trading, select
`OKXEnvironment::Live` on both client config builders and use live credentials.
The node uses `Environment::Live` in both cases.

Each adapter documents its required variables in the
[integration guide](../integrations/) for that venue.

## Async runtime

`LiveNode::run()` is async and requires a Tokio runtime. Use `#[tokio::main]`
on your main function:

```rust
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();

    // ... node setup ...

    let result = node.run().await;
    let cleanup = node.try_dispose();
    if let (Err(_), Err(e)) = (&result, &cleanup) {
        eprintln!("LiveNode disposal also failed: {e:#}");
    }
    result?;
    cleanup?;
    Ok(())
}
```

## Adapter examples

Most adapters include runnable examples with data testers and execution
testers:

| Adapter             | Example directory                               |
| ------------------- | ----------------------------------------------- |
| Aperiodic           | `crates/adapters/aperiodic/examples/`           |
| Architect AX        | `crates/adapters/architect_ax/examples/`        |
| Betfair             | `crates/adapters/betfair/examples/`             |
| Binance             | `crates/adapters/binance/examples/`             |
| Blockchain          | `crates/adapters/blockchain/examples/`          |
| Bybit               | `crates/adapters/bybit/examples/`               |
| CoinAPI             | `crates/adapters/coinapi/examples/`             |
| Coinbase            | `crates/adapters/coinbase/examples/`            |
| Databento           | `crates/adapters/databento/examples/`           |
| Deribit             | `crates/adapters/deribit/examples/`             |
| Derive              | `crates/adapters/derive/examples/`              |
| dYdX                | `crates/adapters/dydx/examples/`                |
| FinFeed             | `crates/adapters/finfeed/examples/`             |
| GridNews            | `crates/adapters/gridnews/examples/`            |
| Hyperliquid         | `crates/adapters/hyperliquid/examples/`         |
| Interactive Brokers | `crates/adapters/interactive_brokers/examples/` |
| Kalshi              | `crates/adapters/kalshi/examples/`              |
| Kraken              | `crates/adapters/kraken/examples/`              |
| Lighter             | `crates/adapters/lighter/examples/`             |
| OKX                 | `crates/adapters/okx/examples/`                 |
| Polymarket          | `crates/adapters/polymarket/examples/`          |
| Sandbox             | `crates/adapters/sandbox/examples/`             |
| Tardis              | `crates/adapters/tardis/examples/`              |
