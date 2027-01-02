# Rust

Nautilus has a complete Rust implementation under the `crates/` directory.
You can write actors, strategies, run backtests, and trade live without Python.
The domain model is shared with the Python package, which runs user components
on the same Rust engine through PyO3.

:::warning
Method signatures and trait requirements can change between `0.x` minor releases.
See [Versioning](../getting_started/versioning.md) for API stability and deprecation rules.
:::

## System implementations

Nautilus has two paths. Choose the one that matches how you want to author
and deploy the system.

- **Rust**: Pure Rust under `crates/`. Runs without Python.
- **Python**: [Python user components](python.md) running on the Rust core through PyO3
  bindings under `python/nautilus_trader/`.

### Capability matrix

| Component       | Rust | Python |
| --------------- | ---- | ------ |
| Strategy        | ✓    | ✓      |
| Actor           | ✓    | ✓      |
| DataEngine      | ✓    | ✓      |
| ExecutionEngine | ✓    | ✓      |
| RiskEngine      | ✓    | ✓      |
| BacktestEngine  | ✓    | ✓      |
| BacktestNode    | ✓    | ✓      |
| LiveNode        | ✓    | ✓      |
| OrderEmulator   | ✓    | ✓      |
| Matching engine | ✓    | ✓      |
| Portfolio       | ✓    | ✓      |
| Accounts        | ✓    | ✓      |
| Cache           | ✓    | ✓      |
| MessageBus      | ✓    | ✓      |
| Data catalog    | ✓    | ✓      |
| Indicators      | ✓    | ✓      |
| Exec algorithms | ✓    | ✓      |
| Controller      | -    | ✓      |
| Tearsheets      | -    | ✓      |

Both languages support [TWAP, SPLIT, and custom execution algorithms](execution/algorithms.md).

:::note
The Controller runtime is implemented in Rust and powers the Python `Controller`
base class. The matrix marks it absent for Rust because the supported
registration path (importable controller configs) is Python-only.
:::

### Adapters

| Adapter             | Rust | Python |
| ------------------- | ---- | ------ |
| Aperiodic           | ✓    | ✓      |
| Architect AX        | ✓    | ✓      |
| Betfair             | ✓    | ✓      |
| Binance             | ✓    | ✓      |
| Blockchain          | ✓    | ✓      |
| Bybit               | ✓    | ✓      |
| CoinAPI             | ✓    | ✓      |
| Coinbase            | ✓    | ✓      |
| Databento           | ✓    | ✓      |
| Deribit             | ✓    | ✓      |
| Derive              | ✓    | ✓      |
| dYdX                | ✓    | ✓      |
| FinFeed             | ✓    | ✓      |
| GridNews            | ✓    | ✓      |
| Hyperliquid         | ✓    | ✓      |
| Interactive Brokers | ✓    | ✓      |
| Kalshi              | ✓    | ✓      |
| Kraken              | ✓    | ✓      |
| Lighter             | ✓    | ✓      |
| OKX                 | ✓    | ✓      |
| Polymarket          | ✓    | ✓      |
| Sandbox             | ✓    | ✓      |
| Tardis              | ✓    | ✓      |

### Choosing a path

- **Rust** gives native performance without a Python runtime. All core
  trading functionality is available. Use it for latency-sensitive
  deployments or teams that prefer a compiled language.
- **Python** keeps the Python authoring experience. User components (actors,
  strategies) run on the Rust core for data processing and execution.

## Project setup

The Nautilus crates are published to
[crates.io](https://crates.io/crates/nautilus-backtest). Add them to your
`Cargo.toml`:

```toml
[dependencies]
nautilus-backtest = "0.71"
nautilus-common = "0.71"
nautilus-execution = "0.71"
nautilus-model = { version = "0.71", features = ["test-support"] }
nautilus-trading = { version = "0.71", features = ["examples"] }

anyhow = "1"
log = "0.4"
```

For live trading, add the live crate and the adapter for your venue:

```toml
[dependencies]
nautilus-live = "0.71"
nautilus-okx = "0.71"
```

To track the latest development branch, point all Nautilus dependencies at the same git source. This avoids
type mismatches between crates.io and git versions:

```toml
[dependencies]
nautilus-backtest = { git = "https://github.com/nautechsystems/nautilus_trader.git", branch = "develop" }
nautilus-common = { git = "https://github.com/nautechsystems/nautilus_trader.git", branch = "develop" }
nautilus-execution = { git = "https://github.com/nautechsystems/nautilus_trader.git", branch = "develop" }
nautilus-model = { git = "https://github.com/nautechsystems/nautilus_trader.git", branch = "develop", features = ["test-support"] }
nautilus-trading = { git = "https://github.com/nautechsystems/nautilus_trader.git", branch = "develop", features = ["examples"] }
```

The minimum supported Rust version (MSRV) is **1.101.0**.

### Feature flags

| Flag             | Crate               | Effect                                               |
| ---------------- | ------------------- | ---------------------------------------------------- |
| `high-precision` | `nautilus-model`    | 16-digit fixed precision (default is 9).             |
| `test-support`   | `nautilus-model`    | Test fixtures, builders, specs, and defaults.        |
| `examples`       | `nautilus-trading`  | Example strategies (`EmaCross`, `GridMarketMaker`).  |
| `streaming`      | `nautilus-backtest` | Catalog-based data streaming through `BacktestNode`. |
| `defi`           | `nautilus-model`    | DeFi data types. Implies `high-precision`.           |

:::tip
Standard 9-digit precision handles most traditional finance instruments.
Enable `high-precision` for crypto venues where prices or quantities need more than nine decimal
places.
:::

### Memory allocator

The `nautilus` CLI and Python wheels use [mimalloc](https://crates.io/crates/mimalloc) for Rust
allocations. A Rust binary chooses its own allocator, so add mimalloc to yours to match:

```toml
[dependencies]
mimalloc = "0.1"
```

```rust
use mimalloc::MiMalloc;
use nautilus_common::logging::headers::register_allocator_mimalloc;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

fn main() {
    register_allocator_mimalloc();
}
```

Declaring `GLOBAL` selects mimalloc. Call `register_allocator_mimalloc` at the start of `main`, before
constructing a Nautilus node, so the version header reports `allocator: mimalloc <version>`. Registration
**only updates the header metadata**. It does not select the allocator.

The default system allocator also works. Measure throughput and resident memory on your workload
and platform when comparing allocator choices.
See the [architecture guide](architecture.md#memory-allocation) for background.

## Actors

An actor receives market data, custom data/signals, and system events but does not manage orders. Implement
the `DataActor` trait and use `nautilus_actor!` to wire your `DataActorCore` field into the runtime contract.
Your type implements or derives `Debug`. The macro supplies the native runtime wiring.

User code normally uses the `DataActor` facade methods for subscriptions, cache access, and clock access.

### Handler methods

Override the `DataActor` handlers you need. By default, `on_start` and `on_stop` log a warning.
The other handlers in the table return `Ok(())` without taking action.

| Handler                | Receives                  |
| ---------------------- | ------------------------- |
| `on_start`             | Actor starting.           |
| `on_stop`              | Actor stopping.           |
| `on_component_state`   | `ComponentStateChanged`   |
| `on_queue_state`       | `QueueStateChanged`       |
| `on_socket_state`      | `SocketStateChanged`      |
| `on_data`              | `CustomData`              |
| `on_signal`            | `Signal`                  |
| `on_data_response`     | `DataResponseEnvelope`    |
| `on_book_deltas`       | `OrderBookDeltas`         |
| `on_book_depth`        | `OrderBookDepth`          |
| `on_book`              | `OrderBook` (at interval) |
| `on_quote`             | `QuoteTick`               |
| `on_trade`             | `TradeTick`               |
| `on_bar`               | `Bar`                     |
| `on_instrument`        | `InstrumentAny`           |
| `on_mark_price`        | `MarkPriceUpdate`         |
| `on_index_price`       | `IndexPriceUpdate`        |
| `on_funding_rate`      | `FundingRateUpdate`       |
| `on_option_greeks`     | `OptionGreeks`            |
| `on_option_chain`      | `OptionChainSlice`        |
| `on_instrument_status` | `InstrumentStatus`        |
| `on_instrument_close`  | `InstrumentClose`         |
| `on_time_event`        | `TimeEvent`               |

For a step-by-step walkthrough, see the
[Write an Actor (Rust)](../how_to/write_rust_actor.md) how-to guide.
For an actor with market-data subscriptions, see
[`DataTester`](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/testkit/src/testers/data).

## Strategies

A strategy extends an actor with order management. Implement `DataActor` for data handling and use
`nautilus_strategy!` to wire your `StrategyCore` field into the strategy runtime contract. `StrategyCore`
stores the runtime strategy state. Runtime registration requires the native wiring generated by the macro.

Normal strategy logic uses `Strategy` methods and facade methods on `self` to reach that state. Strategies
also override order event handlers on the `Strategy` trait, such as `on_order_filled` (`OrderFilled`) and
`on_order_canceled` (`OrderCanceled`).

The built-in [`OrderBookImbalance`](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/trading/src/examples/strategies/orderbook_imbalance)
uses the same Rust implementation from Rust and Python. Its managed book subscription reads current best
sizes, submits capped FOK or IOC limit orders, and supports dry-run signal reporting.

### Order management

The `Strategy` trait provides order methods through the facade:

| Method                   | Action                                                                                    |
| ------------------------ | ----------------------------------------------------------------------------------------- |
| `submit_order`           | Submit a new order to the venue.                                                          |
| `submit_order_with`      | Build a submission with `position_id`, `client_id`, or `params`; finalize with `.call()`. |
| `submit_order_list`      | Submit a list of orders.                                                                  |
| `submit_order_list_with` | Build a list submission with options; finalize with `.call()`.                            |
| `modify_order`           | Modify price, quantity, or trigger price.                                                 |
| `modify_orders`          | Modify a batch of orders for one instrument.                                              |
| `cancel_order`           | Cancel a specific order.                                                                  |
| `cancel_orders`          | Cancel a batch of orders by client order ID for one instrument.                           |
| `cancel_all_orders`      | Cancel matching orders for an instrument within the selected strategy or client scope.    |
| `close_position`         | Close a position with a market order.                                                     |
| `close_all_positions`    | Close the strategy's open positions for one instrument, optionally filtered by side.      |
| `query_account`          | Request an account update.                                                                |
| `query_order`            | Request an order status update.                                                           |

See [cancel-all routing](execution/index.md#cancel-all-routing) for the scope of `strategy_only`.

The `OrderApi` (accessed through `self.order()`) provides `bon` builders and direct methods:

- **Order and bracket builders (finalize with `.call()`)**: `market`, `limit`, `stop_market`,
  `stop_limit`, `market_to_limit`, `market_if_touched`, `limit_if_touched`,
  `trailing_stop_market`, `trailing_stop_limit`, and `bracket`.
- **List and ID methods**: `create_list`, `generate_client_order_id`, and `generate_order_list_id`.

### Cache and clock access

Cache and clock access report borrow conflicts through different interfaces:

- The cache facade's `try_*` lookups return a lookup error's `Access` variant for borrow conflicts. `NotFound`
  still means the requested data is absent.
- The cache facade's `get()` method and native-backed clock scheduling methods return access errors through
  `anyhow::Result`.
- Existing infallible accessors still panic on conflicts.

Release conflicting borrows before retrying. These errors do not defer callbacks or change their delivery
order.

### Core wiring macros

Rust actors, strategies, and execution algorithms keep their runtime core as a
struct field. The macros tell the traits where that field lives.

| Macro                                          | Core field               | Generates                      |
| ---------------------------------------------- | ------------------------ | ------------------------------ |
| `nautilus_actor!(Type)`                        | `DataActorCore`          | Runtime wiring.                |
| `nautilus_strategy!(Type)`                     | `StrategyCore`           | Runtime wiring and `Strategy`. |
| `nautilus_execution_algorithm!(Type, { ... })` | `ExecutionAlgorithmCore` | Runtime wiring and algorithm.  |

The macros expect a field named `core`. Pass a field name as the second argument when needed. They do not make
the actor, strategy, or `StrategyCore` deref to runtime internals. The execution algorithm macro takes an
`on_order()` implementation block because that method defines the algorithm's required order handling.

### Native traits

Use facade methods by default:

- `actor_id()`
- `trader_id()`
- `is_registered()`
- `config()`
- `strategy_id()`
- `clock()`
- `cache()`
- `order()`
- `portfolio()`

`DataActorNative`, `StrategyNative`, and `ExecutionAlgorithmNative` are for
native-only access below that facade. This section documents engine, runtime, and explicit
latency-sensitive native Rust code, not the portable authoring path.

| Authoring path            | Native traits?   | Normal API                          |
| ------------------------- | ---------------- | ----------------------------------- |
| Native Rust binary        | Only when needed | `Strategy` and `DataActor` facades. |
| Rust launched from Python | Only when needed | Same as native Rust.                |
| Python-authored component | No               | Facades only.                       |

Native traits expose borrowed core state, `Rc<RefCell<_>>`, and runtime references. Use them when native Rust
code intentionally accepts those borrow rules for an explicit latency-sensitive path.

Engine, runtime, registration, PyO3, and testkit code can import `DataActorNative`, `StrategyNative`, or
`ExecutionAlgorithmNative` when they need actor-core, strategy-core, or execution-algorithm-core access. These
types do not cross the Python boundary. Do not use them in ordinary portable actor, strategy, or execution
algorithm logic or Python-authored components.

`ExecutionAlgorithmCore` owns a `DataActorCore`, but it does not deref to one.
Normal execution algorithm logic should use `id()`, `actor_id()`,
`trader_id()`, `clock()`, and `cache()`. Reach for `ExecutionAlgorithmNative`
only when the code needs native execution-algorithm state.

Choose the smallest native handle and keep each borrow scoped. Use `order()`
for normal strategy order construction. Reach for
`order_factory()` only when native code needs the raw mutable factory borrow.

#### `DataActorNative` methods

| Native method | Return shape             | Use when                        |
| ------------- | ------------------------ | ------------------------------- |
| `core()`      | `&DataActorCore`         | Read actor internals.           |
| `core_mut()`  | `&mut DataActorCore`     | Mutate actor internals.         |
| `clock_mut()` | `RefMut<'_, dyn Clock>`  | Need a mutable clock borrow.    |
| `clock_rc()`  | `Rc<RefCell<dyn Clock>>` | Store or pass the shared clock. |
| `cache_ref()` | `Ref<'_, Cache>`         | Need short live-cache reads.    |
| `cache_rc()`  | `Rc<RefCell<Cache>>`     | Mutate, store, or pass cache.   |

Use `try_cache_ref()` and `try_clock_mut()` to handle failed native borrows without panicking. Import
`ComponentAccessError` from `nautilus_common::component`:

- `try_cache_ref()` returns `ComponentAccessError::ReadConflict` when the cache is mutably borrowed.
- `try_clock_mut()` returns `ComponentAccessError::WriteConflict` when the clock is already borrowed.
- Both return `ComponentAccessError::NotRegistered` when registration has not supplied the resource.

The error identifies the resource and attempted operation. Callback reentry can cause a conflict, but a
conflict alone does not establish its cause. See [reentrancy
diagnostics](../developer_guide/callback_dispatch.md#reentrancy-and-dispatch-diagnostics) for message meanings
and corrective action.

#### `StrategyNative` methods

| Native method         | Return shape                | Use when                         |
| --------------------- | --------------------------- | -------------------------------- |
| `strategy_core()`     | `&StrategyCore`             | Read strategy internals.         |
| `strategy_core_mut()` | `&mut StrategyCore`         | Mutate strategy internals.       |
| `order_factory()`     | `RefMut<'_, OrderFactory>`  | Need raw mutable factory borrow. |
| `order_factory_rc()`  | `Rc<RefCell<OrderFactory>>` | Store or pass the factory.       |
| `portfolio_rc()`      | `Rc<RefCell<Portfolio>>`    | Store or pass the portfolio.     |

#### `ExecutionAlgorithmNative` methods

| Native method               | Return shape                  | Use when                              |
| --------------------------- | ----------------------------- | ------------------------------------- |
| `exec_algorithm_core()`     | `&ExecutionAlgorithmCore`     | Read execution algorithm internals.   |
| `exec_algorithm_core_mut()` | `&mut ExecutionAlgorithmCore` | Mutate execution algorithm internals. |

For a step-by-step walkthrough, see the
[Write a Strategy (Rust)](../how_to/write_rust_strategy.md) how-to guide.
For complete examples, see
[`EmaCross`](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/trading/src/examples/strategies/ema_cross)
and
[`GridMarketMaker`](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/trading/src/examples/strategies/grid_mm).

### Running Rust components

Rust strategies, actors, and execution algorithms can run through two paths. The examples below use
strategies, but the same pattern applies to actors through `add_actor` and to execution algorithms through
`add_exec_algorithm`.

#### Pure Rust

Write your strategy and `main` function in Rust, then build a standalone
binary with `cargo build`. This path requires no Python runtime.

```rust
let strategy = GridMarketMaker::new(config);
node.add_strategy(strategy)?;
node.run().await?;
```

See [Run Live Trading (Rust)](../how_to/run_rust_live_trading.md) for a
full walkthrough.

#### Bundled Rust components from Python

Construct a bundled component from its config, then register it with the same methods as a Python
component. The component runs in Rust. Each instance registers once, so construct another instance for
each engine or node.

These classes cover the components that ship with NautilusTrader. Python cannot subclass them. For
custom native components, use pure Rust.

```python
from nautilus_trader.trading import GridMarketMaker, GridMarketMakerConfig

config = GridMarketMakerConfig(
    instrument_id=InstrumentId.from_str("BTC-USDT-SWAP.OKX"),
    max_position=Quantity.from_str("10.0"),
    trade_size=Quantity.from_str("0.1"),
    num_levels=5,
    grid_step_bps=15,
)

node.add_strategy(GridMarketMaker(config))
```

`BacktestEngine`, `BacktestNode`, and `LiveNode` accept these classes, except that only `LiveNode`
accepts `DataTester` and `ExecTester`. `BacktestNode` methods take the run config ID first.

| Class                  | Config                       | Module                    | Method               |
| ---------------------- | ---------------------------- | ------------------------- | -------------------- |
| `CompositeMarketMaker` | `CompositeMarketMakerConfig` | `nautilus_trader.trading` | `add_strategy`       |
| `DeltaNeutralVol`      | `DeltaNeutralVolConfig`      | `nautilus_trader.trading` | `add_strategy`       |
| `EmaCross`             | `EmaCrossConfig`             | `nautilus_trader.trading` | `add_strategy`       |
| `GridMarketMaker`      | `GridMarketMakerConfig`      | `nautilus_trader.trading` | `add_strategy`       |
| `HurstVpinDirectional` | `HurstVpinDirectionalConfig` | `nautilus_trader.trading` | `add_strategy`       |
| `OrderBookImbalance`   | `OrderBookImbalanceConfig`   | `nautilus_trader.trading` | `add_strategy`       |
| `SplitAlgorithm`       | `ExecutionAlgorithmConfig`   | `nautilus_trader.trading` | `add_exec_algorithm` |
| `TwapAlgorithm`        | `ExecutionAlgorithmConfig`   | `nautilus_trader.trading` | `add_exec_algorithm` |
| `DataTester`           | `DataTesterConfig`           | `nautilus_trader.testkit` | `add_actor`          |
| `ExecTester`           | `ExecTesterConfig`           | `nautilus_trader.testkit` | `add_strategy`       |

## Backtesting

For annotated walkthroughs of both APIs, see the
[Run a Backtest (Rust)](../how_to/run_rust_backtest.md) how-to guide.

### `BacktestEngine` (low-level API)

Construct the engine, add venues and instruments, load data, register
strategies, and run. See the full working example:

```bash
cargo run -p nautilus-backtest --features examples --example engine-ema-cross
```

Source:
[`crates/backtest/examples/engine_ema_cross.rs`](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/backtest/examples/engine_ema_cross.rs)

### `BacktestNode` (high-level API)

Loads data from a `ParquetDataCatalog` and supports streaming in
configurable chunk sizes. Requires the `streaming` feature on
`nautilus-backtest`. See the full working example:

```bash
cargo run -p nautilus-backtest --features examples,streaming --example node-ema-cross
```

Source:
[`crates/backtest/examples/node_ema_cross.rs`](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/backtest/examples/node_ema_cross.rs)

## Live trading

For an annotated walkthrough, see the
[Run Live Trading (Rust)](../how_to/run_rust_live_trading.md) how-to guide.

The `LiveNode` connects to real venues and data sources through adapter clients. The builder
pattern configures data and execution clients, then `run()` starts the async
event loop. Each adapter provides its own factory and config types.

| Adapter             | Example                                         |
| ------------------- | ----------------------------------------------- |
| Architect AX        | `crates/adapters/architect_ax/examples/`        |
| Betfair             | `crates/adapters/betfair/examples/`             |
| Binance             | `crates/adapters/binance/examples/`             |
| Blockchain          | `crates/adapters/blockchain/examples/`          |
| Bybit               | `crates/adapters/bybit/examples/`               |
| Coinbase            | `crates/adapters/coinbase/examples/`            |
| Databento           | `crates/adapters/databento/examples/`           |
| Deribit             | `crates/adapters/deribit/examples/`             |
| Derive              | `crates/adapters/derive/examples/`              |
| dYdX                | `crates/adapters/dydx/examples/`                |
| Hyperliquid         | `crates/adapters/hyperliquid/examples/`         |
| Interactive Brokers | `crates/adapters/interactive_brokers/examples/` |
| Kraken              | `crates/adapters/kraken/examples/`              |
| Lighter             | `crates/adapters/lighter/examples/`             |
| OKX                 | `crates/adapters/okx/examples/`                 |
| Polymarket          | `crates/adapters/polymarket/examples/`          |
| Sandbox             | `crates/adapters/sandbox/examples/`             |
| Tardis              | `crates/adapters/tardis/examples/`              |

Most adapters include `node_data_tester.rs` and `node_exec_tester.rs`
examples. These test data requests, streaming, and order execution
against live venues.

## Related guides

- [Python](python.md) - Python ownership, runtime, and public API boundaries.
- [Write an Actor (Rust)](../how_to/write_rust_actor.md) - Step-by-step actor walkthrough.
- [Write a Strategy (Rust)](../how_to/write_rust_strategy.md) - Step-by-step strategy walkthrough.
- [Run a Backtest (Rust)](../how_to/run_rust_backtest.md) - BacktestEngine and BacktestNode usage.
- [Run Live Trading (Rust)](../how_to/run_rust_live_trading.md) - LiveNode setup and venue connection.
- [Architecture](architecture.md) - System design and data/execution flow.
- [Actors](actors.md) - Actor concepts (applies to both Python and Rust).
- [Strategies](strategies.md) - Strategy concepts and handler reference.
- [Events](events/) - Event types and handler dispatch.
- [Backtesting](backtesting/) - Backtest concepts and matching engine behavior.
