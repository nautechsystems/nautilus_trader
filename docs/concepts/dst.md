# DST

<!-- Keep this title as "DST"; longer titles do not render well in the left navigation. -->

Deterministic simulation testing (DST) runs NautilusTrader under a seed-controlled runtime. This
guide defines:

- The reproducibility guarantees for seed-controlled execution.
- The conditions required for those guarantees.
- The source seams and checks that enforce the contract.
- The paths where deterministic execution stops.

Source locations accompany each claim so users and auditors can check the contract against the
code.

:::note
A downstream harness that depends on NautilusTrader's determinism consumes the version of this
document at its pinned NautilusTrader commit. A change to this document is a contract change for
those consumers and should be reviewed as one.
:::

## What DST is

DST controls the sources of nondeterminism in a concurrent system. Within the contract defined
below, one seed determines task scheduling, timer firings, and random values. Two runs with the same
seed, binary, configuration, and platform produce identical observable behavior. Record a failing
seed to replay the same execution.

A conventional async runtime draws scheduling decisions from ambient process state, including:

- Task wake order.
- Timer resolution.
- OS thread scheduling.
- Randomized hash seeds.

A conventional test harness does not control these sources, so a race that appears once in CI can be difficult
to reproduce. DST replaces them with a seeded pseudorandom sequence. Different seeds explore different
interleavings. The same seed selects the same interleaving.

[FoundationDB](https://apple.github.io/foundationdb/testing.html) uses the pattern to test a
production distributed database. In the Rust ecosystem,
[madsim](https://crates.io/crates/madsim) intercepts `tokio` primitives to provide a
deterministic scheduler.

DST targets concurrency defects such as:

- Channel wakeup ordering.
- Drain races during shutdown.
- Startup sequencing.
- Reconciliation ordering.
- Recovery-path correctness.

Other test layers cannot exhaustively cover these interleavings. A deterministic scheduler can
explore them across seeds and replay a failing schedule.

## Goals

| Goal                          | Requirement                                                                                                 |
| ----------------------------- | ----------------------------------------------------------------------------------------------------------- |
| Seed-reproducible execution   | The in-scope runtime produces the same observable behavior for the same seed and inputs.                    |
| Explicit scope                | Each fallback to real time, unseeded randomness, or other nondeterminism is documented.                     |
| Enforcement in source         | Static checks reject banned patterns on the DST path before they rely on reviewer attention.                |
| Minimum required interception | Time, task scheduling, and randomness route through deterministic sources only where the contract needs it. |

## Approach

The implementation has two layers. The first replaces selected `tokio` primitives with `madsim`.
The second controls sources of nondeterminism outside those primitives.

### Layer 1: runtime swap

Under the `simulation` Cargo feature on `nautilus-common`, four facade submodules select simulation
behavior when `RUSTFLAGS="--cfg madsim"` is set:

| Submodule | Covers                                          | Normal build  | Simulation build                                                 | Adoption                                          |
| --------- | ----------------------------------------------- | ------------- | ---------------------------------------------------------------- | ------------------------------------------------- |
| `time`    | Timers, intervals, and monotonic `Instant`.     | `tokio`       | `madsim`                                                         | Complete.                                         |
| `task`    | Spawning and joining async tasks.               | `tokio`       | `madsim`                                                         | Complete.                                         |
| `runtime` | Runtime builder and handle.                     | `tokio`       | `madsim`                                                         | Complete.                                         |
| `signal`  | Process signals such as `ctrl_c` and `SIGTERM`. | `tokio` or OS | `madsim` for `ctrl_c`, a never-completing future for `terminate` | Partial. See [Signal handling](#signal-handling). |

These re-exports live in `nautilus_common::live::dst`. DST-path call sites for `time`, `task`, and `runtime`
import from this module. Normal builds resolve the imports to `tokio`. `simulation` with `cfg(madsim)`
resolves them to `madsim`.

The `sync`, `io`, `fs`, and `net` submodules, plus the `select!` macro, continue to use real `tokio`. The
network crate supplies a separate [transport boundary](#simulated-http-and-websocket-transport) for plaintext
HTTP and Tungstenite WebSocket connections. It does not replace Tokio inside dependencies.

### Layer 2: nondeterminism substitution

Nondeterminism outside the aliased runtime needs explicit seams.

#### Wall-clock time

Wall-clock reads route through `nautilus_core::time::duration_since_unix_epoch`. Under simulation,
the seam calls `madsim::time::TimeHandle::try_current()` to preserve Unix-epoch semantics for order
and fill timestamps.

Plain `#[rstest]` bodies run outside a madsim runtime. In that context, the seam falls back to
`SystemTime::now()`, which uses the same real syscall as a normal build. Production paths under
simulation run inside a madsim runtime and receive virtual time.

Use `nautilus_core::time::block_on_simulation` to give a run fresh state for the global realtime
`AtomicTime`. All tasks polled during the call share this state. The previous state returns when
the call ends or panics. Direct `Runtime::block_on` calls share the active clock scope or use
process-wide state outside a scope. This also applies to the run started by `#[madsim::test]`.
Use `block_on_simulation` for each nested runtime that needs its own clock scope.

#### Monotonic time

Monotonic reads route through `nautilus_common::live::dst::time::Instant`. Normal builds resolve
the type to `tokio::time::Instant`, preserving compatibility with
`#[tokio::test(start_paused = true)]`. Simulation builds resolve it to `madsim::time::Instant`.

#### Network-local monotonic time

Network code routes monotonic reads through `nautilus_network::dst::time`. `nautilus-network` sits
below `nautilus-common` in the dependency graph, so it provides a local re-export module with the
same behavior.

#### Iteration order

Observable iteration order uses `IndexMap`, `IndexSet`, or an explicit sort instead of relying on
`AHashMap` or `AHashSet`. `AHash` randomizes its hasher per process. Stable order is required when
iteration controls event publication or the sequence of draws from a seeded `FillModel`.

#### Select polling order

Each production `tokio::select!` site on the DST path starts with `biased;`. Without it, an unintercepted RNG
chooses the branch polling order.

## Determinism contract

Under the conditions below, a run identified by `(seed, binary hash, configuration hash)` on the
same platform produces bitwise-identical:

- Scheduling order of async tasks.
- Timer firings (virtual monotonic and virtual wall-clock).
- RNG output from `madsim::rand`.
- Delivery order on `tokio::sync` channels.

### Required conditions

The contract holds **only when each row below is satisfied**:

| Source of nondeterminism | Required condition                                                       | Failure when bypassed                                                                                                                                  |
| ------------------------ | ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Build selection          | Enable the `simulation` feature and set `RUSTFLAGS="--cfg madsim"`.      | Either setting alone falls back to real `tokio` without an error. The cfg also activates madsim's libc intercepts for `clock_gettime` and `getrandom`. |
| `tokio::select!`         | Put `biased;` first in each production block on the DST path.            | An unintercepted RNG chooses the polling order.                                                                                                        |
| Monotonic time           | Use `nautilus_common::live::dst::time` or `nautilus_network::dst::time`. | Direct `std::time::Instant::now` reads the host clock.                                                                                                 |
| Wall-clock time          | Use `nautilus_core::time::duration_since_unix_epoch`.                    | Direct clock reads bypass virtual time.                                                                                                                |
| Randomness               | Use `madsim::rand`.                                                      | `rand::thread_rng`, `rand::rng()`, `fastrand`, `getrandom`, and `OsRng` are not intercepted.                                                           |
| Iteration order          | Use `IndexMap`, `IndexSet`, or sort at the point of use.                 | Randomized hash iteration changes observable ordering.                                                                                                 |
| Subscriber order         | Define an explicit order when subscriber effects depend on each other.   | Generated handler IDs can order tied subscribers differently across processes.                                                                         |
| Local tasks              | Gate out `tokio::task::LocalSet` under simulation.                       | `madsim` has no `LocalSet`. Use `spawn_local` without it.                                                                                              |
| Blocking tasks           | Gate out or remove `tokio::task::spawn_blocking`.                        | The blocking call escapes the deterministic scheduler.                                                                                                 |

### Subscriber order

For each publication, the message bus orders matching subscribers by priority, pattern, and
handler ID. Generated handler IDs include the callback address as well as a UUID.

:::warning
Subscribers with the same priority and pattern can run in a different order across processes.
A fixed simulation seed does not control callback addresses.
:::

Use distinct priorities to order hooks on the same delivery path for one publication where the API
supports them. A synchronous handler can run before a queued hook with higher priority. To order work
across delivery paths, publish a follow-up event after the first handler produces its result, and run
the dependent work in that event's subscriber. See
[callback queueing](callback_queueing.md#how-delivery-works).

### Adapter DST contract

An adapter is DST-compliant only when each requirement below holds for each **claimed path**. The
[adapter developer guide](../developer_guide/adapters.md#deterministic-simulation) names the reference
implementation and states the maintained-adapter requirement. This section states the contract itself.

| Requirement          | Rule                                                                                                                                                                                                                                                                   |
| -------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Build boundary       | Exposes and propagates the `simulation` feature. Claimed paths build and run under `cfg(madsim)` with no test-only production behavior.                                                                                                                                |
| Static gate          | Each claimed-path production file covered by `check-dst-conventions`, or a recorded exclusion rationale.                                                                                                                                                               |
| Deterministic inputs | Wall time, monotonic time, timers, randomness, and generated identifiers from the `nautilus_common::live::dst` facade, the `nautilus_core::time` wall-clock seam, or injected declared inputs. Auth inputs from deterministic sources.                                 |
| Async control        | Tasks, timers, and runtime control through the DST facade, `biased;` on each production `select!`, and deterministic connect, reconnect, retry, unsubscribe, and shutdown.                                                                                             |
| Wire identity        | Ordered collections or explicit sorts at each wire and domain emission boundary. Retries and reconnects preserve protocol identifiers and reproduce byte-identical requests from the same declared inputs. Uncertain outcomes use the shared command-failure taxonomy. |
| Controlled transport | Each claimed-path endpoint targets a controlled local peer through supported production configuration. No hardcoded venue host, credentials, or live venue state. Fixed synthetic credentials allowed on private paths.                                                |
| Fresh-process proof  | Same seed, configuration, and peer script produce identical wire transcripts and domain output across fresh processes. At least one calibrated mutation rejected. Upstream pins subscribe bytes and wire fields. Full comparison lives downstream.                     |

A capability the adapter does not claim stays outside the contract until a slice proves it. Slices expand the
proven set. The gates prevent regression.

## Static enforcement

Static enforcement has two layers:

| Layer                   | Enforces                                                                                                                  |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| Clippy policy           | `clippy.toml` and `[workspace.lints.clippy]` reject direct `getrandom::{fill,u32,u64}` calls and `tokio::task::LocalSet`. |
| `check-dst-conventions` | The pre-commit hook applies path-aware and cfg-aware structural checks that Clippy cannot express cleanly.                |

The hook lives at `.pre-commit-hooks/check_dst_conventions.sh` and runs in the standard pre-commit suite and
CI. Its scope varies by rule:

- **Rules 1 to 4 and 6**: the 17 in-scope workspace crates and the audited adapter files in the hook's
  `ADAPTER_PATHS` list.
- **Rule 5**: its two audited files.
- **Rule 7**: the nine crates on the madsim build path, those adapter files, and
  `crates/network/src/websocket/client.rs`.

| Rule | Rejects                                                                                                                                        | Scope or exception                                                                                          |
| ---- | ---------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| 1    | Raw `std::time::Instant::now()`, `SystemTime::now()`, `jiff::Timestamp::now()`, and `jiff::Zoned::now()` reads, including imported bare forms. | Allows the wall-clock seam, audited log or progress timing, and marked lines.                               |
| 2    | Raw `rand::thread_rng`, `rand::rng()`, `fastrand::`, `getrandom::`, `OsRng`, and `Uuid::new_v4()` usage.                                       | Allows cfg-gated and marked lines.                                                                          |
| 3    | Production `tokio::select!` blocks without `biased;` in the first three lines.                                                                 | Excludes tests and marked lines.                                                                            |
| 4    | `std::thread::spawn`, `std::thread::Builder::new`, and `tokio::task::spawn_blocking`.                                                          | Allows test-only, non-madsim, and marked sites.                                                             |
| 5    | `AHashMap` or `AHashSet` in the reconciliation manager and matching engine.                                                                    | Covers the two audited files. The remaining file set stays outside this static rule until audited.          |
| 6    | Direct `tokio::net::TcpStream::connect` and `tokio::net::TcpListener::bind` calls.                                                             | Callers must use `nautilus_network::net`, which swaps to `turmoil::net` under the `turmoil` feature.        |
| 7    | Raw `tokio::{time,task,runtime,signal}` paths in production code on the madsim build path.                                                     | Allows the facade, process-wide real Tokio runtime, test infrastructure, cfg-gated sites, and marked lines. |

Supported Madsim HTTP and WebSocket paths use `nautilus_network::dst::net`. It selects the simulated byte
stream and re-exports `nautilus_network::net` in normal builds.

The hook supports two exception forms:

- An inline `// dst-ok` marker on a specific line, typically accompanied by a short reason (for
  example, log-only wall-clock timing that does not affect state).
- A small file-level allowlist in the hook script itself for sites classified as
  leave-alone in the codebase audit (log timing in the cache module, log-record timestamping
  in the logging bridge and writer, progress reporting in the DeFi module).

The hook excludes:

- Files under `tests/`, `python/`, and `ffi/` directories.
- Files named `tests.rs`, `*_test.rs`, or `*_tests.rs`.
- Items gated by `#[cfg(test)]` or `#[cfg(all(..., test, ...))]` without nested
  predicates before `test`.

These paths are not part of the production DST contract.

### In-scope crates

The transitive closure of `nautilus-live` contains 16 in-scope crates:

- `analysis`
- `common`
- `core`
- `cryptography`
- `data`
- `execution`
- `indicators`
- `live`
- `model`
- `network`
- `persistence`
- `portfolio`
- `risk`
- `serialization`
- `system`
- `trading`

The hook also covers `backtest`, bringing the total to 17 crates.

Adapter crates and infrastructure crates (Redis, Postgres) are out of scope unless an audited slice is
recorded in the adapter's integration guide. An audited slice names the DST-path files the static gate covers
and the exclusion rationale for the rest. It also names the runtime slices the adapter's `dst` tests prove.

:::warning
Static coverage alone does not establish runtime eligibility: covered files may also serve paths
outside a proven runtime slice.
:::

## Simulated HTTP and WebSocket transport

With `simulation` and `cfg(madsim)`, `nautilus-network` executes plaintext HTTP/1.1 requests and Tungstenite
WebSocket connections over Madsim byte streams.

- **HTTP**: production and simulated paths share request defaults, URL and query encoding, and response
  validation. Shared response validation includes buffered body limits and a deadline that covers the body
  read. The simulation branch in `crates/network/src/http/simulation.rs` uses Hyper for the HTTP/1.1 exchange
  and owns its Madsim connection task.
- **WebSocket**: traffic uses the Tungstenite codec. `crates/network/src/dst.rs` routes its owned tasks and
  transport streams to Madsim.

Normal builds use pooled Hyper HTTP connections and Tokio tasks.

Configure controlled `http://` and `ws://` endpoints and select `TransportBackend::Tungstenite`. Simulation
rejects HTTPS/WSS, explicit proxies, and Sockudo before opening a connection. Sockudo's internal timers
require a Tokio runtime. Ambient HTTP proxy settings do not affect the simulated exchange.

Redirect behavior depends on `HttpRedirectPolicy`:

- `Follow` (default): a redirect response with `Location` returns an error instead of following it.
- `Reject`: returns the redirect response to the caller.

The model covers HTTP request bytes, WebSocket message payloads, and domain events. It does not promise
reproducible WebSocket handshake keys or frame masks, TLS records, OS TCP scheduling, partial writes, socket
options, or TCP half-close.

In `crates/network/src/dst/stream.rs`, stream shutdown flushes bytes. Dropping the stream closes the
connection. Combining `simulation`, `cfg(madsim)`, and `turmoil` is a compile error. Run the two simulators in
separate builds.

Simulation sorts request headers by name for reproducible HTTP bytes. This canonical order does not promise
byte-for-byte equality with live request header ordering. Each HTTP request opens a fresh connection.
Connection pooling and keep-alive reuse are not modeled.

Network tests cover transport behavior. They do not establish end-to-end conformance for an adapter, product,
or channel.

## Network seed soaks

[Turmoil](https://crates.io/crates/turmoil) simulates the network under a seeded scheduler. The
`nautilus-network` transport tests use it to reach link and reconnect orderings outside the madsim
runtime swap.

### Fixed-seed nightly tests

The nightly suite runs reproducible scenarios for:

- Initial connection.
- Reconnection.
- Network partitions.
- Closing during reconnection.
- Closing during backoff.
- Repeated server drops with exact message-order assertions.

### Reconnect seed soak

An ignored reconnect test sweeps Turmoil seeds until stopped or until the configured limit is
reached. For each seed, the soak runs the Tungstenite WebSocket backend first. It then runs Sockudo
when the `transport-sockudo` feature is enabled, giving both backends the same schedule search path.

| Variable                                  | Default   | Effect                                              |
| ----------------------------------------- | --------- | --------------------------------------------------- |
| `NAUTILUS_TURMOIL_SOAK_START`             | `0`       | Selects the first seed, allowing a sweep to resume. |
| `NAUTILUS_TURMOIL_SOAK_COUNT`             | Unbounded | Stops after the specified number of seeds.          |
| `NAUTILUS_TURMOIL_SOAK_PROGRESS_INTERVAL` | `100`     | Logs progress after this many seeds per backend.    |

### Run the soak

Run the continuous soak with:

```bash
scripts/soak-network-turmoil.sh
```

Run a bounded soak with:

```bash
env NAUTILUS_TURMOIL_SOAK_COUNT=100 scripts/soak-network-turmoil.sh
```

Each seed enables random node order and link latency from 1 ms to 25 ms. The scenario repeatedly
drops the server, cycles the client through reconnect states, and asserts exact application-message
order.

The soak does not enable Turmoil `fail_rate`. For TCP, packet loss without a retransmit model would
overstate the client delivery contract in an order-preservation test.

### Platform coverage

The Turmoil tests use a simulated network and are not gated to Linux, so the seed sweep also runs on macOS.
Several real localhost socket and WebSocket unit tests use `target_os = "linux"` for CI stability. A macOS run
thus leaves that host TCP coverage untouched. Treat the complete network test set as covered only after a run
on Linux CI or a Linux workstation.

## Implementation notes

These sections map each deterministic seam to its source, purpose, and exceptions.

### Iteration-order seams

Production sites use ordered collections or explicit sorting when iteration is observable on the
DST path.

#### Matching engine

`OrderMatchingEngine` in `crates/execution/src/matching_engine/mod.rs` uses ordered maps and sets for
these fields:

- Bar execution uses `execution_bar_types` and `execution_bar_deltas`.
- Account and order tracking use `account_ids`, `pending_fills`, and `post_match_order_ids`.
- Book consumption uses `bid_consumption` and `ask_consumption`.
- Queue tracking uses `queue_pending`, `queue_ahead_orders`, `queue_ahead_total`, `queue_ids_by_price`,
  and `queue_excess`.

Removals from `queue_pending`, `queue_ahead_orders`, `queue_ahead_total`, and `queue_ids_by_price`
use `.shift_remove()` to preserve the order of the remaining entries.

`MatchingOrders` in `crates/execution/src/matching_engine/orders.rs` shares ordered maps for
`pending_updates`, `pending_triggers`, and `cached_filled_qty` across instrument engines. It also
uses ordered sets for one-triggers-other (OTO) order IDs and a `VecDeque` for OTO commands.
The engine inserts cancels at the front, resizes immediately after any pending cancels, and
releases at the back.

#### Reconciliation manager

Rule 5 covers `crates/live/src/execution/manager.rs`. The `orders` and `fills` maps in
`ReconciliationResult` use `IndexMap` in `crates/execution/src/reconciliation/types.rs`.

#### Account balances

The account trait returns `IndexMap` from:

- `balances`
- `balances_total`
- `balances_free`
- `balances_locked`
- `starting_balances`

Balance and margin storage on `BaseAccount` and `MarginAccount` also uses `IndexMap`. The `commissions` and
`leverages` fields stay `AHashMap`.

#### Position commissions

`Position::commissions()` in `crates/model/src/position.rs` collects the values of an `IndexMap`
in insertion order. Position snapshots in `crates/model/src/events/position/snapshot.rs` preserve
that order.

#### Portfolio aggregation

`PortfolioState` in `crates/portfolio/src/portfolio.rs` stores `unrealized_pnls`, `recorded_closes`,
and `net_positions` in `IndexMap` collections. `realized_pnls()` iterates an `IndexSet` of instrument IDs and
aggregates results in an `IndexMap<Currency, Money>`. `accumulate_mark_values` adds mark values to
an `IndexMap<Currency, Decimal>`.

#### Data engine

`crates/data/src/engine/` uses ordered storage for `book_snapshot_counts`, `bar_aggregators`, and
`BookSnapshotInfos`. Iterated removals use `.shift_remove()`.

#### Execution engine

`ExecutionEngine.clients` uses `IndexMap`. The `client_ids` and `venues` accumulators in
`get_clients_for_orders()` use `IndexSet`.

#### Backtest engine and exchange

`BacktestEngine.venues` and `SimulatedExchange.matching_engines` preserve venue and instrument
iteration order for:

- Settlement.
- Expiration.
- Liquidation.
- Seeded `FillModel` draws.

The source locations are `crates/backtest/src/engine/` and `crates/backtest/src/exchange/`.

#### Trading algorithm

`strategy_event_handlers` in `crates/trading/src/algorithm/core.rs` uses `IndexMap` to drive ordered
`msgbus::unsubscribe_*` fan-out.

#### Analyzer

`account_balances` and `account_balances_starting` in `crates/analysis/src/analyzer.rs` use
`IndexMap`.

#### Cache API

`get_orders_for_ids` and `get_positions_for_ids` in `crates/common/src/cache/mod.rs` sort returned
vectors by `client_order_id` and `position_id`. The underlying storage keeps `AHashSet` because it
has set semantics.

#### Instrument store

`InstrumentStore.instruments` in `crates/common/src/providers.rs` uses `IndexMap` with the `ahash`
hasher. The order is observable in adapters that publish one `DataEvent::Data(Data::Instrument(_))` per entry
from `get_all()` or `list_all()`.

#### Order emulator

`on_reset` in `crates/execution/src/order_emulator/emulator.rs` unsubscribes in a stable order.

1. `subscribed_quotes()` and `subscribed_trades()` sort the instrument IDs from the `quote_handlers`
   and `trade_handlers` fields, both of type `AHashMap`. The emulator unsubscribes quotes first, then trades.
   This keeps the seeded `UUID4::new()` draws for the unsubscribe commands in the same order across runs.
1. The emulator drains the `subscribed_strategies` set (`AHashSet`) and sorts the strategy IDs before
   unsubscribing from order events.

#### WebSocket subscriptions

`topics_from_map` in `crates/network/src/websocket/subscription.rs` sorts its returned vector to preserve
reconnect replay order behind `all_topics()` while storage stays on `DashMap` with `AHashSet` values.

#### Unordered collection limits

`AHashMap` / `AHashSet` sites in the `nautilus-live` closure are lookup-only, behind concurrent
shared-ownership wrappers (`Arc<DashMap>`, `AtomicMap`), or feed into commutative aggregation.
`backtest` contains additional hash collections outside rule 5's two-file enforcement scope,
including pre-run validation and result maps. Treat their iteration order as outside the static
guarantee until each path is audited.

### Time seams

Remaining `Instant::now` and `SystemTime::now` sites are tests, file-allowlisted locations, or
marked exceptions:

| Location                             | Use                                                      | Treatment                                                  |
| ------------------------------------ | -------------------------------------------------------- | ---------------------------------------------------------- |
| `crates/common/src/testing.rs`       | `wait_until` and `wait_until_async` timers.              | Inline `// dst-ok`: test controls use real time by design. |
| `crates/execution/src/engine/mod.rs` | Initialization log timing in `load_cache`.               | Inline `// dst-ok`: timing does not affect DST state.      |
| `crates/common/src/cache/mod.rs`     | Timing in `check_integrity` and `audit_own_order_books`. | File allowlist.                                            |
| `crates/model/src/defi/reporting.rs` | Progress logging.                                        | File allowlist.                                            |
| `crates/core/src/time.rs`            | Wall-clock seam definition.                              | Explicit seam exception.                                   |

`jiff::Timestamp::now` and `jiff::Zoned::now` are hook-banned in the in-scope crates. The remaining
timestamp call sites are the logging bridge and writer, scoped out under
[Logging runs on real OS threads](#logging-runs-on-real-os-threads).
`crates/core/src/datetime.rs::is_within_last_24_hours` routes through
`nautilus_core::time::nanos_since_unix_epoch()` and compares in `u64` nanos directly.

### Randomness seams

Production randomness on the DST path uses the following seams.

#### UUID generation

`crates/core/src/uuid.rs::UUID4::new()` uses `madsim::rand::thread_rng()` inside a madsim runtime
under simulation. Normal builds and plain `#[rstest]` bodies outside a madsim runtime use
`rand::rng()`.

Production simulation paths run inside the runtime and consume seeded bytes. Order and event
factories in `nautilus-common` and `nautilus-risk` reach this seam.

#### Fill model randomness

`crates/execution/src/models/fill.rs::default_std_rng()` follows the same runtime split.
`ProbabilisticFillState::new()` calls it when no seed is provided. When a caller supplies a seed,
`StdRng::seed_from_u64` is deterministic without the seam.

#### Random matching-engine IDs

The `use_random_ids` path in `crates/execution/src/matching_engine/ids_generator.rs` calls
`nautilus_core::UUID4::new()` for position and venue order IDs. The default ID scheme,
`{venue}-{raw_id}-{count}`, is deterministic without random bytes.

#### Reconnect jitter

`crates/network/src/backoff.rs` samples `madsim::rand::thread_rng()` inside the simulation runtime.
Normal builds and calls outside a Madsim runtime use `rand::rng()`. Restarting the runtime with the
same seed restarts the simulated jitter sequence.

### Tokio submodule split

The common facade routes `time`, `task`, `runtime`, and `signal` through `madsim`. Direct uses of
Tokio's `sync`, `io`, `fs`, and `net` submodules, plus `select!`, stay on real `tokio` under simulation.
The network-local `dst::net` boundary separately selects Madsim byte streams for the supported
HTTP and WebSocket paths.

A global Tokio network replacement would also affect dependencies such as:

- `tokio-tungstenite`
- `tokio-rustls`
- `hyper-util`
- `hyper-rustls`

The network-local boundary avoids that global replacement by supplying a stream to Hyper and Tungstenite. TLS
stays outside its simulation scope.

The in-scope direct uses are:

| Location                              | Real Tokio surface                         | Boundary                                                                 |
| ------------------------------------- | ------------------------------------------ | ------------------------------------------------------------------------ |
| `crates/network/src/net.rs`           | `tokio::net::{TcpListener, TcpStream}`     | Re-exports the normal transport behind the `crate::net` seam.            |
| `crates/network/src/socket/client.rs` | `tokio::io::{AsyncReadExt, AsyncWriteExt}` | Performs I/O on the selected transport.                                  |
| `crates/network/src/tls.rs`           | `tokio::io::{AsyncRead, AsyncWrite}`       | Defines TLS I/O bounds.                                                  |
| `crates/network/src/socket/types.rs`  | `tokio::io::{ReadHalf, WriteHalf}`         | Splits `MaybeTlsStream<TcpStream>`. `TcpStream` comes from `crate::net`. |

These paths use real sockets even under simulation. The `tokio::sync` channel implementation also stays real,
but madsim schedules its sender and receiver tasks. Channel delivery order thus stays part of the
deterministic scheduling contract.

### Raw thread escape rules

Rule 4 of the hook bans raw thread spawning outside three escape cases:

- Items gated by `#[cfg(test)]` or `#[cfg(all(..., test, ...))]` without nested
  predicates before `test`.
- `#[cfg(not(madsim))]` or `#[cfg(not(all(feature = "simulation", madsim)))]` production
  sites (for example, the logging writer thread).
- An inline `// dst-ok` marker.

`tokio::task::LocalSet` and `tokio::task::spawn_blocking` are not supported under `madsim`. The codebase audit
found no production sites for either inside the in-scope crates. New sites must carry a cfg gate or
`// dst-ok` marker.

### Logging tests under simulation

The logging writer thread is cfg-gated out under simulation. Under `cfg(madsim)` log events are dropped. Tests
that initialize the file-logging writer would either hang or assert against an empty log file. Thus, the
affected submodules are gated out at the module boundary:

- `crates/common/src/logging/logger.rs::tests::serial_tests`.
- `crates/common/src/logging/macros.rs::tests`.

`logger.rs::tests::sim_tests::test_init_under_madsim_skips_writer_thread_and_forces_bypass`
runs under simulation and pins the gated behavior.

## Scope boundaries

The contract is limited by the boundaries below. Each subsection identifies behavior that can vary between
runs or stays outside the audited DST path.

### Python and FFI are not in DST scope

DST runs under a native Rust test harness and does not start a Python interpreter. The contract
excludes:

- PyO3 bindings under `crates/*/src/python/`.
- Rust FFI modules under `crates/core/src/ffi/` and `crates/model/src/ffi/`.
- The Python package under `python/nautilus_trader/`.

Code reachable only through these bindings is out of scope. Any Rust path reachable from the native
DST harness must satisfy the contract, even when the same type is also exported through a binding.

The `check-dst-conventions` hook encodes this policy by skipping `/python/` and `/ffi/` paths in the
in-scope crates. Clock, RNG, and threading calls behind those paths do not apply to the contract.

DST primarily covers the order lifecycle, reconciliation, matching, risk, and execution state
machines in the Rust engine. User strategies are replayable only when written in Rust or driven
through a Rust-native test harness.

A Python strategy can vary its command stream by:

- Calling `time.time()`.
- Issuing arbitrary network requests.
- Relying on OS thread scheduling.

The Rust core processes that command stream according to its deterministic contract, but DST does
not guarantee end-to-end replay from a Python entry point.

### Platform-scoped

`madsim`'s libc overrides for `clock_gettime` and `getrandom` are platform-specific. The contract
does not claim cross-platform bitwise reproducibility. A seed that reproduces a failure on Linux
x86_64 may not reproduce it on macOS aarch64.

### Non-aliased dependencies escape silently

A dependency escapes the simulator without an error when it reaches the OS through:

- Direct `libc` calls.
- A `std::net` bypass.
- Unrouted randomness such as `fastrand` or `OsRng`.

The in-scope crates have been audited. Adapter and infrastructure crates require separate audits
before entering the DST path.

### Transport scope limits

The following dependencies use real `tokio` internally:

- `tokio-tungstenite`
- `tokio-rustls`
- `hyper-util`
- `hyper-rustls`
- `redis`
- `sqlx`

The [simulated HTTP and WebSocket transport](#simulated-http-and-websocket-transport) supplies Madsim streams
to the supported plaintext paths. Raw socket clients, TLS, Redis, and SQL stay outside that boundary. Turmoil
provides the separate network simulation described in [Network seed soaks](#network-seed-soaks).

The following test modules drive real localhost sockets and are cfg-gated out under
`all(feature = "simulation", madsim)`:

- `crates/network/src/http/client.rs::tests`
- `crates/network/src/http/tests.rs`
- `crates/network/src/socket/client.rs::tests`
- `crates/network/src/socket/client.rs::rust_tests`
- `crates/network/src/websocket/client.rs::tests`
- `crates/network/src/websocket/client.rs::rust_tests`
- `crates/network/tests/integration/websocket_proxy.rs`

Their production paths reach madsim time primitives through `dst::time::*`, which panic when called
from a `#[tokio::test]` runtime.

The retry modules in `crates/network/src/retry.rs` run under both runtimes. Their test attributes switch
between `#[tokio::test(start_paused = true)]` and `#[madsim::test]`. Time reads and sleeps use
`crate::dst::time`. Explicit virtual-time advances use a cfg-gated `advance_clock` function. The same test
bodies thus cover normal and simulation builds.

### Signal handling

`nautilus_common::live::dst::signal` exposes routed `ctrl_c` and `terminate` re-exports. The run loop in
`crates/live/src/node/mod.rs` uses them. Under `cfg(madsim)`, tests can inject node shutdown through
`madsim::runtime::Handle::send_ctrl_c`. Adapter binary entry points still call `tokio::signal::ctrl_c`
directly and stay out of scope.

### Logging runs on real OS threads

The logging subsystem spawns a writer thread through `std::thread::Builder` and uses `std::sync::mpsc`. Under
simulation, the thread is not spawned and log events are dropped. Log output is outside the determinism
contract: the writer only writes, never reads or mutates simulation state.

### Adapters

End-to-end adapter behavior stays outside the upstream simulation test scope. Depending on the adapter,
unaudited paths contain:

- Direct `jiff::Timestamp::now` or `jiff::Zoned::now` calls.
- Direct `SystemTime::now` calls.
- Unrouted RNG calls.
- Raw transport clients.

An adapter must be audited for these sites before the DST contract covers its behavior.

## Relationship to other testing layers

DST complements existing testing. It does not replace any of it.

| Layer                   | Covers                                               | DST relationship                                |
| ----------------------- | ---------------------------------------------------- | ----------------------------------------------- |
| Unit tests              | Pure logic, calculations, parsers, transformers.     | Unchanged.                                      |
| Integration tests       | Component interaction, I/O boundaries.               | Unchanged. DST runs alongside, not in place of. |
| Property-based tests    | Invariants over input domains (parsers, roundtrips). | Unchanged.                                      |
| Acceptance tests        | End-to-end backtest and live scenarios.              | Unchanged.                                      |
| Deterministic sim (DST) | Async timing, scheduling, recovery correctness.      | Adds seed-replayable exploration.               |

DST covers async concurrency and state-machine correctness. Representative failures include:

- A shutdown message dropped under one task wakeup order.
- A reconciliation event lost when iteration order changes.

The other testing layers keep responsibility for their existing scopes.

## Status

### Runtime swap

Layer 1 is implemented. `nautilus_common::live::dst` exposes routed re-exports for `time`, `task`, `runtime`,
and `signal`. Production call sites for `time`, `task`, and `runtime` use the seam. Signal adoption stays
partial. See [Signal handling](#signal-handling).

### Nondeterminism substitution

Layer 2 is implemented across the 17 in-scope crates. Seams cover wall-clock time, monotonic time,
randomness, and observable iteration order. [Implementation notes](#implementation-notes) lists the
audited paths and remaining exceptions.

### Static enforcement status

`check-dst-conventions` runs in pre-commit and CI. It covers the load-bearing structural conditions
and permits reviewed per-line exceptions through `// dst-ok`.

### Runtime verification limit

Verification covers seam tests and static checks. This repository does not compare complete
adapter runs across fresh processes.

### Simulation smoke gate

The nightly workflow and local pre-flight use the same DST targets:

| Entry point                           | Relevant order                                            | Purpose                                                  |
| ------------------------------------- | --------------------------------------------------------- | -------------------------------------------------------- |
| `.github/workflows/nightly-tests.yml` | `check-code-sim` > `cargo-test-sim`                       | Runs the nightly and manually dispatched DST smoke gate. |
| `make pre-flight`                     | `check-code-sim` > `cargo-test-sim` > `cargo-test-extras` | Fails early on DST lint before the Rust test suites.     |

`check-code-sim` runs pinned stable Clippy with `--features simulation` and `cfg(madsim)` across
`nautilus-common`, `nautilus-core`, `nautilus-event-store`, `nautilus-network`,
`nautilus-execution`, `nautilus-live`, `nautilus-aperiodic`, and `nautilus-gridnews`. A separate
`--no-default-features` invocation compiles and lints the OKX, CoinAPI, Derive, FinFeed, Kalshi, and Lighter adapters.

`cargo-test-sim` runs nextest three times. The two standard-precision runs use the same package groups as Clippy.

| Precision | Packages                                                                                                                                                         | Features                    | Selection                                                                                                                |
| --------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------- | ------------------------------------------------------------------------------------------------------------------------ |
| Standard  | `nautilus-common`, `nautilus-core`, `nautilus-event-store`, `nautilus-network`, `nautilus-execution`, `nautilus-live`, `nautilus-aperiodic`, `nautilus-gridnews` | `simulation`                | All compatible tests for common, event store, network, execution, Aperiodic, and GridNews. Selected live and core tests. |
| Standard  | OKX, CoinAPI, Derive, FinFeed, Kalshi, and Lighter                                                                                                               | `simulation`                | Library and integration tests matching `dst::`, plus all compatible FinFeed and Kalshi tests, with defaults off.         |
| High      | `nautilus-common`, `nautilus-execution`                                                                                                                          | `simulation,high-precision` | All tests in both packages.                                                                                              |

Nextest compiles the selected library and test targets, so the gate does not run a separate Cargo
build. The invocations resolve each feature set once across their package sets. Together they
exercise seam-routed `QuantityRaw` (`u64` / `u128`) and `PriceRaw` (`i64` / `i128`) paths at both fixed-point widths.

#### Common tests

The standard-precision run executes all simulation-compatible `nautilus-common` tests. Its feature
graph propagates `nautilus-core/simulation`, selecting the `wall_clock_now` cfg branch throughout
the suite.

Plain `#[rstest]` bodies run outside a madsim runtime and use the seam's `SystemTime::now()` fallback.
This is the same path madsim's libc shim takes outside a runtime.

The `LiveClock` test module is cfg-gated out because its plain `#[rstest]` cases start `LiveTimer`
tasks without a madsim runtime, and most wait for wall-clock progress.

`live::dst::tests::test_dst_wall_clock_advances_with_virtual_time` runs under `#[madsim::test]` and
asserts that `nanos_since_unix_epoch` advances with `madsim::time::sleep`. This pins virtual
wall-clock behavior inside the runtime.

#### Event store tests

The standard-precision run executes all simulation-compatible `nautilus-event-store` tests. It exercises the
synchronous event and marker writers under `cfg(madsim)`, including deterministic sequence ordering. Tests
that depend on blocking OS threads keep native coverage and are gated out because those threads run outside
madsim's scheduling control.

The event-store smoke lane compiles and tests its existing simulation implementation without
extending the static convention hook to event-store production code.

#### Live startup reconciliation

The live selection covers `dst` and task tests, targeted report collection, and acceptance of bulk,
position, and targeted reports.

The startup reconciliation regression runs under madsim. It verifies that a pending mass-status request
reaches its configured timeout and reports the expected error. It also verifies node cleanup.
The full timeout and cleanup flow never enters a real Tokio timer.

#### Network tests

The run executes all `nautilus-network` tests except transport-bound modules cfg-gated out at the
source. Coverage includes virtual-time seam tests for sleep, timeout, and the rate limiter, plus the
retry suites that exercise backoff timing. `crates/network/tests/simulation.rs` adds WebSocket
reconnect, unsupported endpoint and Sockudo rejection, and jitter reset checks. Unit tests in
`crates/network/src/http/simulation.rs` cover request bytes, response limits, body deadlines,
cancellation, redirect policy, and HTTPS/proxy rejection.

`#[madsim::test]` uses a varying seed by default and reports it on failure. Set `MADSIM_TEST_SEED`
to replay a schedule. The `dst smoke (cfg madsim)` job in `.github/workflows/nightly-tests.yml`
selects five consecutive seeds from `GITHUB_RUN_NUMBER * MADSIM_TEST_NUM`. The jitter runtime-reset
test pins its own seed and complements the cross-seed network checks.

#### Execution tests

The run executes all `nautilus-execution` tests. These plain `#[rstest]` cases exercise cfg-gated branches in
the matching engine, fill model, and execution engine without entering a madsim runtime. `default_std_rng()`
thus takes its host-RNG fallback in these tests.

#### Core seam tests

The focused `nautilus-core` selection pins `wall_clock_now` against virtual time.

#### Adapter tests

Aperiodic and GridNews run their simulation-compatible tests alongside the core packages. The separate adapter run
selects tests matching `dst::` in the library and `integration` targets for OKX, CoinAPI, Derive, and Lighter
with default features disabled. This includes Derive's WebSocket handler test for progress when both
the command and frame queues are ready.
These cases exercise transport wire fields and lifecycle behavior.
See the tested scope for [OKX](../integrations/okx.md#deterministic-simulation-testing),
[CoinAPI](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/coinapi/tests/integration/dst.rs),
[Derive](../integrations/derive.md#deterministic-simulation-testing), and
[Lighter](../integrations/lighter.md#deterministic-simulation-testing).
WebSocket paths include subscribe bytes and authentication frames.

FinFeed and Kalshi run all simulation-compatible library and integration tests with default features
disabled. FinFeed covers requests, WebSocket streams, polling, and lifecycle events. Its bar tests
reset the process-wide atomic clock before each simulated runtime starts its tasks, so sequential
in-process seed repetitions remain isolated.
Its [conformance reference](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/finfeed/tests/README.md) maps exact HTTP request
bytes, authentication and attribution headers, and domain output to the tested capabilities.

#### Overall gate coverage

`#[madsim::test]` cases in `nautilus-common`, `nautilus-core`, `nautilus-network`,
`nautilus-live`, and the audited adapters provide deterministic-scheduler coverage. The complete
gate catches drift in the cfg-gated seams but does not verify end-to-end adapter determinism.

## Further reading

- `.pre-commit-hooks/check_dst_conventions.sh` defines the seven enforcement rules in full and
  documents the `// dst-ok` marker convention.
- [FoundationDB testing philosophy](https://apple.github.io/foundationdb/testing.html).
- [TigerBeetle simulation testing blog posts](https://tigerbeetle.com/blog/).
- [madsim repository](https://github.com/madsim-rs/madsim), the deterministic runtime.
- [Turmoil repository](https://github.com/tokio-rs/turmoil), the deterministic network simulator.
