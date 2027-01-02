# Configure a Live Trading Node

Set up a `LiveNode` for live market connectivity. For the node lifecycle, see
[Live trading](../concepts/live.md). For command outcomes, see
[Execution policies](../concepts/execution/policies.md#command-outcomes). For state recovery, see
[Execution reconciliation](../concepts/execution/reconciliation.md).

:::danger[Jupyter notebooks not recommended for live trading]
Do not run live trading nodes in Jupyter notebooks. The node owns a long-running loop on the
calling thread, and notebook lifecycle controls make production operation unsafe:

- Cells can run out of order, kernels can crash, and state can disappear.
- Notebooks lack the logging, monitoring, and graceful shutdown needed for production trading.

Use Jupyter for backtesting, analysis, and experimentation. For live trading, run nodes
as standalone Python scripts or services.
:::

:::warning[One LiveNode per process]
A `LiveNode` holds exclusive ownership of the process runtime. Building a second node while
the first still owns that runtime fails. Add multiple strategies to a single node, or run
additional nodes in separate processes.

See [Processes and threads](../concepts/architecture.md#processes-and-threads) for details.
:::

:::warning[Do not block the event loop]
User code on the event loop thread (strategy callbacks, actor handlers, and time event callbacks)
must return quickly. This applies to both Python and Rust. Blocking operations like model
inference, heavy calculations, or synchronous I/O cause missed fills, stale data, and
delayed order submissions. Offload long-running work to an executor or a separate thread/process.
:::

:::info[Platform differences]
Windows signal handling differs from Unix-like systems. If you are running on Windows, please read
the note on [Windows signal handling](#windows-signal-handling) for guidance on graceful shutdown
behavior and Ctrl+C (SIGINT) support.
:::

## LiveNodeConfig

`LiveNodeConfig` owns the node's core component settings. Register clients directly with
`LiveNode.builder(...)`, or set `data_clients` and `exec_clients` on the config and pass it to
`LiveNode.build(...)` or `LiveNodeBuilder.from_config(...)`. Supply the corresponding
`data_factories` and `exec_factories` for configs without an importable factory.
See [Client registration](../developer_guide/python_adapters.md#register-clients-with-the-node)
for factory lookup and routing. For background on defaults and `Option<T>` semantics, see
the [Configuration](../concepts/configuration.md) concept guide.

```python
from nautilus_trader.common import Environment
from nautilus_trader.common import LogLevel
from nautilus_trader.config import CacheConfig
from nautilus_trader.config import LiveDataEngineConfig
from nautilus_trader.config import LiveExecutionEngineConfig
from nautilus_trader.config import LiveNodeConfig
from nautilus_trader.config import LiveRiskEngineConfig
from nautilus_trader.config import LoggerConfig
from nautilus_trader.config import MessageBusConfig
from nautilus_trader.config import PortfolioConfig
from nautilus_trader.live import LiveNodeBuilder
from nautilus_trader.model import TraderId

config = LiveNodeConfig(
    environment=Environment.LIVE,
    trader_id=TraderId.from_str("MY-TRADER-001"),
    logging=LoggerConfig(stdout_level=LogLevel.INFO),
    cache=CacheConfig(),
    msgbus=MessageBusConfig(),
    data_engine=LiveDataEngineConfig(),
    risk_engine=LiveRiskEngineConfig(),
    exec_engine=LiveExecutionEngineConfig(),
    portfolio=PortfolioConfig(),
)
builder = LiveNodeBuilder.from_config("My Node", config)
```

### Core configuration parameters

| Setting                       | Default      | Description                                                                      |
| ----------------------------- | ------------ | -------------------------------------------------------------------------------- |
| `trader_id`                   | "TRADER-001" | Unique trader identifier (name-tag format); the tag must be unique across nodes. |
| `instance_id`                 | `None`       | Optional unique instance identifier.                                             |
| `timeout_connection_secs`     | 60.0         | Connection timeout in seconds.                                                   |
| `timeout_reconciliation_secs` | 30.0         | Timeout for startup reconciliation and each continuous report collection.        |
| `timeout_portfolio_secs`      | 10.0         | Portfolio initialization timeout.                                                |
| `timeout_disconnection_secs`  | 10.0         | Disconnection timeout.                                                           |
| `delay_post_stop_secs`        | 10.0         | Delay for residual events after stopping.                                        |

:::warning[Trader ID tag uniqueness]
The tag after the final hyphen is what reaches generated client order IDs, order list IDs, and
position IDs; the name before it does not. Two nodes trading the same venue account must therefore
use different tags, because `MY-TRADER-001` and `OTHER-TRADER-001` share the tag `001` and can
produce identical IDs. Setting `use_uuid_client_order_ids` on the strategy removes the
exposure for client order IDs only: order list IDs and position IDs keep the tag either way, so
unique tags remain required.
:::

### Cache database configuration

Rust-native live systems keep cache behavior in `CacheConfig` and Redis connection settings in
`RedisCacheConfig`.

```rust
use nautilus_common::{
    cache::{CacheConfig, database::CacheDatabaseFactory},
    enums::SerializationEncoding,
};
use nautilus_infrastructure::redis::cache::RedisCacheConfig;

let config = CacheConfig {
    encoding: SerializationEncoding::MsgPack,
    timestamps_as_iso8601: true,
    buffer_interval_ms: Some(100),
    flush_on_start: false,
    ..Default::default()
};

let database = RedisCacheConfig {
    host: Some("localhost".to_string()),
    port: Some(6379),
    username: Some("nautilus".to_string()),
    password: Some("pass".to_string()),
    connection_timeout: 2,
    response_timeout: 2,
    ..Default::default()
};
```

Attach the adapter after building the Rust-native node and before starting it. The node restores
the database before reconciliation when `exec_engine.load_cache` is enabled, which is the default.

```rust
use nautilus_live::node::{LiveNode, config::LiveNodeConfig};
use nautilus_model::identifiers::TraderId;

let node_config = LiveNodeConfig {
    trader_id: TraderId::from("TRADER-001"),
    cache: Some(config.clone()),
    ..Default::default()
};
let mut node = LiveNode::build("LiveNode".to_string(), Some(node_config))?;
let cache_database = database
    .create(node.trader_id(), node.instance_id(), config)
    .await?;
node.set_cache_database(cache_database)?;
let result = node.run().await;
node.dispose();
result?;
```

Set `CacheConfig.flush_on_start = true` to clear the attached backing instead of restoring it. A
Postgres backing clears only the node's trader rows.

For native clients, Python injects the same database config through `LiveNodeBuilder`. The node
constructs and owns the adapter when it starts. Nodes with custom Python clients cannot use a
cache database backing in either launch mode because their callbacks require an asyncio loop.

```python
from nautilus_trader.common import Environment
from nautilus_trader.infrastructure import RedisCacheConfig
from nautilus_trader.config import LiveExecutionEngineConfig
from nautilus_trader.live import LiveNode
from nautilus_trader.model import TraderId

node = (
    LiveNode.builder("LiveNode", TraderId("TRADER-001"), Environment.LIVE)
    .with_cache_database_factory(RedisCacheConfig(host="localhost", port=6379))
    .with_exec_engine_config(
        LiveExecutionEngineConfig(
            snapshot_orders=True,
            snapshot_positions=True,
        ),
    )
    .with_load_state(True)
    .with_save_state(True)
    .build()
)

try:
    node.run()
finally:
    node.dispose()
```

Pass `PostgresCacheConfig` instead to back the cache with Postgres. Any other object raises
`NotImplementedError` from `with_cache_database_factory`, and a failed database connection fails
`run()`. Database-backed nodes must use `run()` because `run_async()` rejects cache database
backings that would block the host event loop.

A Postgres backing loads, writes, and flushes only the node's trader, so nodes with different
trader IDs can share one database. See [Cache](../concepts/cache.md) for what a scoped flush keeps
and how to assign account events persisted before trader scoping.

With `snapshot_orders=True`, the execution engine persists an order snapshot during submission
processing and after each state change. Order snapshots require a Redis or Postgres cache backing.

With `snapshot_positions=True`, the execution engine publishes a snapshot when a position opens,
changes, or closes. Set `snapshot_positions_interval_secs` independently to add periodic snapshots
of every open position. Redis and Postgres cache backings persist both paths. Without backing, the
snapshots remain available on the in-process message bus but are not persisted.

`with_load_state` and `with_save_state` control actor and strategy state persistence with a Redis or
Postgres backing. On startup the kernel passes non-empty persisted state to `on_load`; when stopping
or disposing the node it persists whatever `on_save` returns.

:::warning
State persistence is not continuous checkpointing. The kernel saves state at most once per run, so a
`SIGKILL` or a crash loses every change since the last save. Dispose the node so `dispose()` closes
the backing and flushes buffered writes; returning straight from `run()` can drop the final save.
:::

### MessageBus configuration

Message bus behavior stays in `MessageBusConfig`. Redis connection settings live in
`RedisMessageBusConfig`, which implements `MessageBusBackingFactory` and constructs the backing
from those settings.

Run this Rust example on a multithreaded Tokio runtime, such as
`#[tokio::main(flavor = "multi_thread")]`. Redis message bus disposal blocks in place and
requires that runtime when called from async code.

```rust
use nautilus_common::{
    enums::{Environment, SerializationEncoding},
    msgbus::MessageBusConfig,
};
use nautilus_infrastructure::redis::msgbus::RedisMessageBusConfig;
use nautilus_live::node::LiveNode;
use nautilus_model::identifiers::TraderId;

let config = MessageBusConfig {
    encoding: SerializationEncoding::Json,
    timestamps_as_iso8601: true,
    use_instance_id: false,
    types_filter: Some(vec!["QuoteTick".to_string(), "TradeTick".to_string()]),
    stream_per_topic: false,
    autotrim_mins: Some(30),
    heartbeat_interval_secs: Some(1),
    ..Default::default()
};

let redis_config = RedisMessageBusConfig {
    connection_timeout: 2,
    response_timeout: 2,
    ..Default::default()
};

let trader_id = TraderId::from("TRADER-001");
let mut node = LiveNode::builder(trader_id, Environment::Live)?
    .with_msgbus_config(config)
    .with_external_msgbus_factory(Box::new(redis_config))
    .build()?;
let result = node.run().await;
node.dispose();
result?;
```

Python injects the Redis config through `LiveNodeBuilder`:

```python
from nautilus_trader.common import Environment
from nautilus_trader.common import MessageBusConfig
from nautilus_trader.infrastructure import RedisMessageBusConfig
from nautilus_trader.live import LiveNode
from nautilus_trader.model import TraderId

trader_id = TraderId("TRADER-001")
message_bus = MessageBusConfig(
    external_streams=["external-stream"],
    stream_per_topic=False,
)
redis_config = RedisMessageBusConfig(
    host="localhost",
    port=6379,
)
node = (
    LiveNode.builder("LiveNode", trader_id, Environment.LIVE)
    .with_msgbus_config(message_bus)
    .with_external_msgbus_factory(redis_config)
    .build()
)
try:
    node.run()
finally:
    node.dispose()
```

Existing code can continue passing `RedisMessageBusFactory(redis_config)` to
`with_external_msgbus_factory`.

`MessageBusConfig` alone does not install a backing. Pair it with a factory as shown above. The
factory always installs external egress, and calling `run()` also consumes the configured external
streams. Entries already in a stream before the node starts are not replayed. `run_async()` runs
the same lifecycle as `run()`, so a node hosted on a caller's event loop services external
message-bus ingress too. See [message bus backing
configuration](../concepts/message_bus.md#backing-config) for lifecycle and ingress details.
External producers that write directly to Redis must supply the required `type` field. See
[external egress and ingress](../concepts/message_bus.md#external-egress-and-ingress) for the wire
fields and Python custom-data registration.

## Multi-venue configuration

A node can connect to multiple venues or register multiple clients for one venue. This example
registers Binance Spot and USD-M futures data clients. It selects public JSON streams for Spot
because the default SBE streams require Ed25519 credentials.

```python
from nautilus_trader.adapters.binance import BinanceDataClientConfig
from nautilus_trader.adapters.binance import BinanceDataClientFactory
from nautilus_trader.adapters.binance import BinanceEnvironment
from nautilus_trader.adapters.binance import BinanceProductType
from nautilus_trader.adapters.binance import BinanceSpotMarketDataMode
from nautilus_trader.common import Environment
from nautilus_trader.live import LiveNode
from nautilus_trader.model import TraderId

node = (
    LiveNode.builder(
        "BINANCE-MULTI-CLIENT-001",
        TraderId.from_str("MULTI-VENUE-001"),
        Environment.LIVE,
    )
    .add_data_client(
        "BINANCE_SPOT",
        BinanceDataClientFactory(),
        BinanceDataClientConfig(
            product_type=BinanceProductType.SPOT,
            environment=BinanceEnvironment.LIVE,
            spot_market_data_mode=BinanceSpotMarketDataMode.Json,
        ),
    )
    .add_data_client(
        "BINANCE_FUTURES",
        BinanceDataClientFactory(),
        BinanceDataClientConfig(
            product_type=BinanceProductType.USD_M,
            environment=BinanceEnvironment.LIVE,
        ),
    )
    .build()
)
```

Both clients use the `BINANCE` venue. A venue route selects only one client. Pass
`client_id=ClientId("BINANCE_SPOT")` or `client_id=ClientId("BINANCE_FUTURES")` when requesting
or subscribing to data so the command reaches the intended market. Import `ClientId` from
`nautilus_trader.model`.

## ExecutionEngine configuration

`LiveExecutionEngineConfig` controls order processing, execution events, and
venue reconciliation. For full details see the
[API Reference](/docs/python-api-latest/live.html#nautilus_trader.live.LiveExecutionEngineConfig).

### Reconciliation

Recovers missed order and position events to keep system state consistent with the venue.

| Setting                         | Default | Description                                                                   |
| ------------------------------- | ------- | ----------------------------------------------------------------------------- |
| `reconciliation`                | True    | Activate reconciliation at startup to align internal state with the venue.    |
| `reconciliation_lookback_mins`  | None    | How far back (minutes) to request past events for reconciling uncached state. |
| `reconciliation_instrument_ids` | None    | Include list of instrument IDs to reconcile.                                  |
| `filtered_client_order_ids`     | None    | Client order IDs to skip during reconciliation (for venue-side duplicates).   |

See [Execution reconciliation](../concepts/execution/reconciliation.md) for details.

### Order filtering

Controls which order events and reports the system processes, preventing conflicts
across trading nodes.

| Setting                            | Default | Description                                                                 |
| ---------------------------------- | ------- | --------------------------------------------------------------------------- |
| `filter_unclaimed_external_orders` | False   | Drop unclaimed external orders so they do not affect the strategy.          |
| `filter_position_reports`          | False   | Drop position status reports. Useful when multiple nodes trade one account. |

:::note[Order tagging behavior]
Reconciliation tags orders by origin:

- **`VENUE` tag**: unclaimed external orders discovered at the venue.
- **`RECONCILIATION` tag**: synthetic orders generated to align position discrepancies.

When `filter_unclaimed_external_orders` is enabled, the engine drops unclaimed venue orders and can
still generate synthetic reconciliation orders. With startup reconciliation enabled, an unresolved
in-scope position report blocks startup.
:::

### Continuous reconciliation

Continuous reconciliation keeps runtime execution state aligned after startup by checking
in-flight orders, polling open orders, checking position status, and auditing own order books.
Configure the loop with these settings. For runtime state-transition rules, retry coordination,
and caveats, see [Runtime checks](../concepts/execution/reconciliation.md#runtime-checks).

`submission_recovery_policy` defaults to `SubmissionRecoveryPolicy.RETAIN_UNRESOLVED`.
When automatic recovery exhausts its retries, an unacknowledged submission can remain unresolved
until a later venue event or report arrives. If retained submissions remain unresolved after
`delay_post_stop_secs`, shutdown returns an error. See
[Terminal reconciliation provenance](../concepts/execution/policies.md#terminal-reconciliation-provenance)
for pending cancels, updates, and local resolution.

| Setting                              | Default        | Description                                                                                                                                                                                    |
| ------------------------------------ | -------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `inflight_check_interval_ms`         | 2,000&nbsp;ms  | How often to check in-flight order status. Set to 0 to disable.                                                                                                                                |
| `inflight_check_threshold_ms`        | 5,000&nbsp;ms  | Time before an in-flight order triggers a venue status check. Lower if colocated.                                                                                                              |
| `inflight_check_retries`             | 5&nbsp;retries | Retry attempts to verify an in-flight order with the venue.                                                                                                                                    |
| `open_check_interval_secs`           | None           | How often (seconds) to check open orders at the venue. `None` disables the check. Use a positive interval such as 5 to 10 seconds.                                                             |
| `open_check_open_only`               | True           | When true, bulk queries request open orders; targeted queries can recover terminal reports. When false, bulk queries include full history (resource-intensive).                                |
| `open_check_lookback_mins`           | 60&nbsp;min    | Venue query lookback. Missing orders last updated before this window keep their local status. `None` removes the time filter.                                                                  |
| `open_check_threshold_ms`            | 5,000&nbsp;ms  | Minimum time since last cached event before acting on venue discrepancies.                                                                                                                     |
| `open_check_missing_retries`         | 5&nbsp;checks  | Eligible missing-order checks before a targeted status query.                                                                                                                                  |
| `max_single_order_queries_per_cycle` | 10             | Cap on single-order queries per cycle. Prevents rate-limit exhaustion.                                                                                                                         |
| `single_order_query_delay_ms`        | 100&nbsp;ms    | Delay (ms) between single-order queries to avoid rate limits.                                                                                                                                  |
| `reconciliation_startup_delay_secs`  | 10.0&nbsp;s    | Grace period after startup reconciliation before scheduling continuous checks. Applies when startup reconciliation is enabled.                                                                 |
| `own_books_audit_interval_secs`      | None           | Interval (seconds) between audits that remove own-book orders the cache no longer holds as active. None disables.                                                                              |
| `position_check_interval_secs`       | None           | Interval (seconds) between position consistency checks. On discrepancy, queries for missing fills. None disables. Recommended: 30-60s.                                                         |
| `position_check_lookback_mins`       | 60&nbsp;min    | Lookback window (minutes) for querying fill reports on position discrepancy.                                                                                                                   |
| `position_check_threshold_ms`        | 5,000&nbsp;ms  | Minimum time since last local activity before acting on position discrepancies, and how long a fill that fails to apply defers synthetic reconciliation.                                       |
| `position_check_retries`             | 3&nbsp;retries | Max attempts per instrument/account before the engine stops retrying that discrepancy. Once exceeded, an error is logged and the discrepancy is no longer actively reconciled until it clears. |

:::warning

- **`open_check_lookback_mins`**: a shorter window leaves more missing orders outside
  the window for automatic recovery. Use a window that covers the orders you expect to recover.
- **`open_check_threshold_ms`**: increase if venue timestamps lag the local clock, so
  recently updated orders are not marked missing prematurely.
- **`reconciliation_startup_delay_secs`**: do not reduce below 10 seconds in production.
  The delay lets the system stabilize after startup reconciliation before continuous
  checks begin.

:::

### Additional options

| Setting                            | Default | Description                                                                                                        |
| ---------------------------------- | ------- | ------------------------------------------------------------------------------------------------------------------ |
| `allow_overfills`                  | False   | Allow fills exceeding order quantity (logs warning). Useful when reconciliation races fills.                       |
| `generate_missing_orders`          | True    | Generate reconciliation orders from unmatched fill and position reports.                                           |
| `snapshot_orders`                  | False   | Persist order snapshots during submission processing and after each state change when cache backing is configured. |
| `snapshot_positions`               | False   | Publish position snapshots on open, change, and close, and persist them when cache backing is configured.          |
| `snapshot_positions_interval_secs` | None    | Interval (seconds) between position snapshots.                                                                     |
| `debug`                            | False   | Enable debug logging for execution.                                                                                |

### Memory management

Periodically purges closed orders, closed positions, and account events from the
in-memory cache, keeping memory bounded during long-running or HFT sessions. Purging persisted
closed orders, closed positions, and Redis account events is optional.

| Setting                                | Default | Description                                                                        |
| -------------------------------------- | ------- | ---------------------------------------------------------------------------------- |
| `purge_closed_orders_interval_mins`    | None    | How often (minutes) to purge closed orders from memory. Recommended: 10-15 min.    |
| `purge_closed_orders_buffer_mins`      | None    | How long (minutes) an order must be closed before purging. Recommended: 60 min.    |
| `purge_closed_positions_interval_mins` | None    | How often (minutes) to purge closed positions from memory. Recommended: 10-15 min. |
| `purge_closed_positions_buffer_mins`   | None    | How long (minutes) a position must be closed before purging. Recommended: 60 min.  |
| `purge_account_events_interval_mins`   | None    | How often (minutes) to purge account events from memory. Recommended: 10-15 min.   |
| `purge_account_events_lookback_mins`   | None    | How old (minutes) an account event must be before purging. Recommended: 60 min.    |
| `purge_from_database`                  | False   | Also purge persisted closed orders, closed positions, and Redis account events.    |

Set a positive interval to enable the purge loop. An unset or zero interval disables that loop.
Each loop delegates to the [cache purge APIs](../concepts/cache.md#purging-cached-data).
If you use Redis, check the [Redis cache requirements](../concepts/cache.md#redis) before enabling
`purge_from_database`.

## Strategy configuration

For a complete parameter list see the `StrategyConfig`
[API Reference](/docs/python-api-latest/trading.html#nautilus_trader.trading.StrategyConfig).

### Identification

| Setting        | Default | Description                                                                |
| -------------- | ------- | -------------------------------------------------------------------------- |
| `strategy_id`  | None    | Unique strategy identifier.                                                |
| `order_id_tag` | None    | Unique tag appended to this strategy's order IDs; cannot contain a hyphen. |

### Order management

| Setting                         | Default | Description                                                                                        |
| ------------------------------- | ------- | -------------------------------------------------------------------------------------------------- |
| `oms_type`                      | None    | [OMS type](../concepts/execution/index.md#oms-configuration) for position ID and order processing. |
| `use_uuid_client_order_ids`     | False   | Use UUID4 values for client order IDs.                                                             |
| `external_order_instrument_ids` | None    | Serializable intent to claim external orders and reconciliation activity by instrument.            |
| `manage_contingent_orders`      | False   | Manage open, non-active-local OTO, OCO, and OUO relationships.                                     |
| `manage_gtd_expiry`             | False   | Manage GTD expirations for orders.                                                                 |
| `cancel_algo_orders_on_start`   | False   | Request cancellation of working execution algorithm orders on start.                               |

See [Claiming external orders](../concepts/strategies.md#claiming-external-orders) for active claim
lifecycle and runtime updates, and [Live restarts](../concepts/execution/algorithms.md#live-restarts)
for the orders that `cancel_algo_orders_on_start` selects.

The `OrderEmulator` retains active-local contingent orders. See
[Advanced orders](../concepts/orders/advanced.md#strategy-managed-contingencies) for ownership and
venue-support boundaries.

Read these runtime settings through `strategy.config`; the strategy itself does not duplicate
them as direct properties.

## Windows signal handling

`LiveNode` handles Ctrl+C (SIGINT) and, on Unix, SIGTERM in its Rust run loop. Python
`run()` handles interrupts on the main thread. With `run_async()` or Python `run()`
on a worker thread, the host handles signals. Before starting the node, capture
`handle = node.handle()` on the node's owning thread. Share that handle with the host
and call `handle.stop()` from its signal handler to request graceful shutdown.
