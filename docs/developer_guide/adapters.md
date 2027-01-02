# Adapters

## Introduction

Use this guide to build or extend a Rust-native adapter for NautilusTrader. Adapters connect the
platform to venues and data providers, preserve venue semantics, produce valid Nautilus domain
events, and make uncertain outcomes explicit. They implement the platform data and execution
client traits in Rust, then expose configs, factories, and selected low-level APIs to Python
through PyO3.

:::note
For out-of-tree adapters implemented in Python or an independent Rust/PyO3 package, use the
[Python adapter interface](python_adapters.md). This guide covers in-tree Rust adapters.
:::

Use reference adapters selectively. Their layouts reflect different venue protocols, product
families, and implementation histories.

| Adapter            | Useful reference                                                                                       |
| ------------------ | ------------------------------------------------------------------------------------------------------ |
| [Bybit][bybit]     | Multi-product HTTP and WebSocket clients, options data, and execution outcome handling.                |
| [OKX][okx]         | Public, private, and business WebSocket endpoints with broad instrument coverage.                      |
| [Binance][binance] | Spot and futures product splits, trading WebSockets, and SBE market data.                              |
| [Kraken][kraken]   | Spot and futures submodules with distinct HTTP, WebSocket, data, and execution paths.                  |
| [Lighter][lighter] | Layer-2 signing, canonical benchmarks, coverage-guided fuzzing, and detailed execution state handling. |
| [Derive][derive]   | JSON-RPC data and execution, EIP-712 signing, canonical benchmarks, and invariant-based fuzzing.       |

This guide distinguishes four kinds of guidance:

- **Shared rules** come from common traits, network abstractions, hooks, or CI.
- **Common patterns** appear in several adapters but allow other designs.
- **Examples** show one sound implementation without making it mandatory.
- **Exceptions** are valid when venue semantics or protocol boundaries require them.

## Conformance

An adapter conforms when it satisfies each rule below that applies to it, or documents an exception. Name the
venue behavior that makes the exception necessary. Keep the exception inside the adapter. Add a test that
fails if the venue no longer needs the exception. [Phase 7](#phase-7-prove-conformance) sequences the work
that proves conformance.

### Adapter foundations

| Rule                                                                                       | Applies to         |
| ------------------------------------------------------------------------------------------ | ------------------ |
| [Repository and Python wiring](#repository-and-python-wiring)                              | New adapter crates |
| [Credentials and secret handling](#credentials-and-secret-handling)                        | Every adapter      |
| [Configurations](#configurations-configrs)                                                 | Every adapter      |
| [Symbols and instrument identity](#symbols-and-instrument-identity)                        | Every adapter      |
| [Venue payload modeling and precision](#modeling-venue-payloads)                           | Every adapter      |
| [Client traits and factories](#client-traits-and-factories-datars-executionrs-factoriesrs) | Every adapter      |

### Runtime and client lifecycle

| Rule                                                            | Applies to                 |
| --------------------------------------------------------------- | -------------------------- |
| [Connection lifecycle](#connection-lifecycle-connect)           | Data and execution clients |
| [Data events and request freshness](#data-client)               | Data clients               |
| [Instrument definition updates](#instrument-definition-updates) | Data and execution clients |
| [Backpressure](#backpressure)                                   | Every adapter              |
| [Task management](#task-management)                             | Every adapter              |
| [Deterministic simulation](#deterministic-simulation)           | Maintained adapters        |

### Execution and reconciliation

| Rule                                                                                          | Applies to        |
| --------------------------------------------------------------------------------------------- | ----------------- |
| [Execution client boundaries](#execution-client)                                              | Execution clients |
| [Reconciliation reports](#reconciliation-reports)                                             | Execution clients |
| [Commission failure handling](#commission-failure-handling)                                   | Execution clients |
| [Bounded mass-status reports](#bounded-mass-status-reports)                                   | Execution clients |
| [Instrument resolution during reconciliation](#instrument-resolution-during-reconciliation)   | Execution clients |
| [Tracked and external execution updates](#tracked-and-external-execution-updates)             | Execution clients |
| [Event ordering and deduplication](#event-ordering-and-deduplication)                         | Execution clients |
| [Order command outcome policy](#order-command-outcome-policy)                                 | Execution clients |
| [Submission recovery policy](#submission-recovery-policy)                                     | Execution clients |
| [Naming the evidence classes](#naming-the-evidence-classes)                                   | Execution clients |
| [Diagnostics and strategy-facing reasons](#separate-diagnostics-from-strategy-facing-reasons) | Execution clients |

### Transport and streaming

| Rule                                                                            | Applies to                           |
| ------------------------------------------------------------------------------- | ------------------------------------ |
| [Request flow](#request-flow)                                                   | HTTP clients                         |
| [Request signing and authentication](#request-signing-and-authentication)       | HTTP and WebSocket request paths     |
| [Error handling and retry logic](#error-handling-and-retry-logic)               | HTTP and WebSocket request paths     |
| [Rate limiting](#rate-limiting)                                                 | HTTP and WebSocket clients           |
| [Handler initialization handshake](#handler-initialization-handshake-setclient) | WebSocket clients                    |
| [Authentication](#authentication)                                               | WebSocket clients                    |
| [Subscription management](#subscription-management)                             | WebSocket clients                    |
| [Message routing](#message-routing)                                             | WebSocket clients                    |
| [Reconnection and shutdown](#reconnection-and-shutdown)                         | WebSocket clients                    |
| [Order book recovery](#order-book-recovery-ownership)                           | Clients that synchronize order books |

The [data testing specification](spec_data_testing.md) and
[execution testing specification](spec_exec_testing.md) hold the scenarios that prove these
contracts against a venue.

### Shared baseline

Use the shared implementation of each piece below. Then select any state structure that satisfies its contract.
The shared type carries the contract and keeps behavior comparable across venues. A local structure must prove
the same contract through its own implementation.

The baseline does not apply to two execution clients that implement the same trait without trading
through a venue API:

- [Sandbox](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/sandbox/src/execution.rs) simulates fills locally.
- [Blockchain](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/blockchain/src/execution/client.rs) executes on-chain behind
  the `defi` feature.

Deterministic simulation is mandatory for maintained adapters. [Deterministic simulation](#deterministic-simulation)
defines the contract, seams, gates, and the bar for new adapters.

| Target                     | Shared piece                                                                                                                              | Contract                                                                      |
| -------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| Command outcome evidence   | [`CommandFailure`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/execution/failure.rs)                   | [Naming the evidence classes](#naming-the-evidence-classes)                   |
| Order identity and context | [`OrderIdentity` and `OrderContext`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/execution/context.rs) | [Tracked and external updates](#tracked-and-external-execution-updates)       |
| Replay deduplication       | [`FifoCache` and `FifoCacheMap`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/cache/fifo.rs)          | [Event ordering and deduplication](#event-ordering-and-deduplication)         |
| Order denial reasons       | [`OrderDeniedReason`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/model/src/events/order/denied_reason.rs)      | [Diagnostics and reasons](#separate-diagnostics-from-strategy-facing-reasons) |
| Task lifecycle             | [`TaskGroup`, `TaskSlot`, and `SharedTaskSlot`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/task.rs)   | [Task management](#task-management)                                           |
| Ingestion precision        | [Domain numeric types](rust.md#domain-numeric-types)                                                                                      | [Venue payload modeling](#modeling-venue-payloads)                            |
| HTTP transport             | [`HttpClient`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/http/client.rs)                          | [Request flow](#request-flow)                                                 |
| Authentication state       | [`AuthTracker`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/websocket/auth.rs)                      | [Authentication](#authentication)                                             |
| Subscription identity      | [`SubscriptionState`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/websocket/subscription.rs)        | [Subscription management](#subscription-management)                           |
| Reconnect requests         | [`request_reconnect`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/websocket/client.rs)              | [Reconnection and shutdown](#reconnection-and-shutdown)                       |
| Data request completion    | [`DataRequestFailed`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/messages/data/mod.rs)              | [Request completion](#request-completion)                                     |
| Order book recovery        | [`nautilus_live::book`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/book/mod.rs)                       | [Order book recovery](#order-book-recovery-ownership)                         |
| Retry machinery            | [`RetryManager`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/retry.rs)                              | [Error handling and retry logic](#error-handling-and-retry-logic)             |
| Inferred fill commission   | [`ExecutionClient`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/clients/execution.rs)                | [Commission failure handling](#commission-failure-handling)                   |
| Time, tasks, and runtime   | [`nautilus_common::live::dst`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/live/dst.rs)              | [Deterministic simulation](#deterministic-simulation)                         |
| Wall-clock reads           | [`duration_since_unix_epoch`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/core/src/time.rs)                     | [Deterministic simulation](#deterministic-simulation)                         |

A venue can transmit a discrete value as an IEEE-754 field, rather than a decimal string or JSON number. For
this case, document the exception at the parsing boundary. Keep `f64` inside that boundary.

Retry classification is the exception to this table: it stays adapter-owned because venue status
codes and rate-limit semantics differ. The shared machinery around it is not. See
[error handling and retry logic](#error-handling-and-retry-logic) for both halves.

### Deterministic simulation

Every maintained adapter, an Official-tier adapter per
[ADAPTERS.md](https://github.com/nautechsystems/nautilus_trader/blob/develop/ADAPTERS.md#adapter-tiers), must satisfy the
[adapter DST contract](../concepts/dst.md#adapter-dst-contract). An adapter that does not yet
conform carries a venue-scoped migration record tracking the gap. Unclaimed capabilities stay
outside the contract until a slice proves them.

OKX is the reference implementation. It proves the contract through shared seams, static gates, and
behavioral gates:

- **Seams**: The `nautilus_common::live::dst` facade supplies time, tasks, runtime, and signals. The
  `nautilus_core::time` seam supplies wall-clock access. `nautilus-network` supplies simulated HTTP and
  WebSocket transport. The baseline table above lists the shared subscription, reconnect, and retry machinery.
- **Static gates**: For adapters, `check-dst-conventions` checks only the audited production files listed in
  `ADAPTER_PATHS` in `.pre-commit-hooks/check_dst_conventions.sh`. The nightly `dst-smoke` gate runs the
  simulation Clippy and test legs.
- **Behavioral gates**: `crates/adapters/okx/tests/integration/dst.rs` pins exact subscribe bytes and exact
  per-operation wire fields against controlled local peers. Complete wire-to-domain fresh-process comparison
  lives in the downstream harness.

The [OKX integration guide's DST section](../integrations/okx.md#deterministic-simulation-testing)
records the audited slice.

A new adapter proves the contract from its first transport:

1. Add each DST-path file to `ADAPTER_PATHS` when you add the file.
1. Drive each endpoint from configuration to a local peer.
1. Pin the wire bytes before you expand the slice.

Do not introduce a shared abstraction until a second adapter proves the same boundary is needed.

## Structure of an adapter

The Rust crate is the source of truth for protocol behavior. An adapter commonly separates these
concerns:

```text
crates/adapters/<adapter>/
├── Cargo.toml
├── src/
│   ├── book/                # When order books need synchronization and recovery
│   ├── common/              # Shared credentials, enums, models, parsing, symbols, and URLs
│   ├── http/                # Typed requests, responses, signing hooks, and transport client
│   │   ├── client.rs
│   │   ├── error.rs
│   │   ├── models.rs
│   │   ├── parse.rs
│   │   └── query.rs
│   ├── websocket/           # Streaming transport, protocol messages, parsing, and routing
│   │   ├── client.rs
│   │   ├── handler.rs
│   │   ├── messages.rs
│   │   ├── parse.rs
│   │   ├── subscription.rs  # When subscription identity or replay needs a boundary
│   │   └── dispatch.rs      # When execution routing needs a boundary
│   ├── config.rs
│   ├── data.rs              # Or data/ when product implementations need a split
│   ├── execution.rs         # Or execution/ when product implementations need a split
│   ├── factories.rs
│   ├── python/              # PyO3 projection
│   ├── signing/             # When authentication or transaction signing is a subsystem
│   └── lib.rs
├── tests/
│   ├── integration/         # Public Rust boundary tests
│   └── stress/              # Live order book stress harness
├── test_data/               # Canonical venue payloads and protocol vectors
├── benches/                 # When confirmed hot paths warrant benchmarks
│   ├── common/              # Shared benchmark fixtures
│   ├── data.rs
│   ├── exec.rs
│   └── micros.rs
├── fuzz/                    # When untrusted codecs warrant coverage-guided fuzzing
│   ├── fuzz_targets/
│   └── README.md
├── examples/                # Rust tester nodes and focused usage examples
├── bin/                     # Optional protocol inspection or capture tools
└── README.md
```

Python and documentation surfaces sit outside the crate:

```text
python/nautilus_trader/adapters/<adapter>/  # Public package and generated stubs
examples/live/<adapter>/                    # Python data and execution testers
python/tests/unit/adapters/<adapter>/       # Public Python package tests
docs/integrations/<adapter>.md              # User-facing integration guide
```

Only `Cargo.toml` and `src/lib.rs` are universal crate boundaries. Add the other modules when the
adapter needs them:

- Put order book synchronization and recovery under `book/`.
- Put symbols, credentials, URLs, shared enums, and shared parsing under `common/`.
- Put transport models, typed requests, signing, and HTTP clients under `http/`. Define venue request and
  response bodies in `models.rs` and query parameters in `query.rs`.
- Put frames, messages, subscription state, routing, and WebSocket clients under `websocket/`. Define venue
  frames and messages in `messages.rs`.
- Implement live data and execution traits in `data.rs` and `execution.rs`. If the venue exposes materially
  different protocols, use product submodules as an alternative.
- Keep PyO3 projection code under `python/`.
- Organize integration tests by public boundary or product. Do not force all adapters into the
  same filenames.

Define venue wire types in these modules regardless of visibility, and import them into clients, handlers,
and parsers. Put wire models shared across transports under `common/`. Product submodules keep the same
split. For other protocols, such as raw TCP streams, define wire types in a dedicated module beside the client
that uses them. A partial struct that only probes a payload may stay local to the function that uses it.

Keep adapter-internal types, such as handler commands and dispatch state, in the module that owns them.

Product-specific splits are legitimate when product families have different protocols. A shared
client can also span distinct endpoints when request and state semantics remain common. Match the
venue's real boundaries and keep shared behavior above those splits.

An adapter's public Python package lives under `python/nautilus_trader/adapters/<adapter>/` and usually
re-exports generated bindings. Change Rust binding metadata or other generator inputs, then run
`make py-stubs`. Do not edit generated `.pyi` files.

### Repository and Python wiring

A new adapter crate must be discoverable by each build surface that owns it:

| Surface                       | Required change                                                                                                                                                           | Enforcement or proof                                                                                                                                                    |
| ----------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Root Rust workspace           | Add the crate to the members and workspace dependencies in [`Cargo.toml`](https://github.com/nautechsystems/nautilus_trader/blob/develop/Cargo.toml).                     | Workspace metadata and targeted Cargo checks discover the crate.                                                                                                        |
| Workspace test inventory      | Add the crate to `ADAPTER_CRATES` in the [`Makefile`](https://github.com/nautechsystems/nautilus_trader/blob/develop/Makefile).                                           | The [workspace coverage check](https://github.com/nautechsystems/nautilus_trader/blob/develop/scripts/ci/check-workspace-test-coverage.sh) requires one test inventory. |
| PyO3 crate                    | Add the optional dependency and feature propagation in [`crates/pyo3/Cargo.toml`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/pyo3/Cargo.toml). | Building the matching PyO3 feature compiles the adapter projection.                                                                                                     |
| PyO3 root module              | Register the adapter module in [`crates/pyo3/src/lib.rs`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/pyo3/src/lib.rs).                         | The conventions hook treats this module list as the public API allowlist.                                                                                               |
| Adapter PyO3 registry         | Register each applicable factory and config extractor with `get_global_pyo3_registry()`.                                                                                  | Factory boundary tests prove Python config objects reach the Rust factories.                                                                                            |
| Python package and user guide | Add package projection, tests, examples, and an integration guide only for capabilities the adapter exposes.                                                              | Import, generated drift, example build, and documentation checks cover these surfaces.                                                                                  |

The [Nautilus conventions hook](https://github.com/nautechsystems/nautilus_trader/blob/develop/.pre-commit-hooks/check_nautilus_conventions.sh) treats the
PyO3 module list as a public API allowlist. The
[PyO3 conventions hook](https://github.com/nautechsystems/nautilus_trader/blob/develop/.pre-commit-hooks/check_pyo3_conventions.sh) also enforces:

- Stub metadata uses `nautilus_trader.adapters.<adapter>`.
- Runtime extension imports use `nautilus_trader._libnautilus.<adapter>`.
- A Rust function renamed with `#[pyo3(name = ...)]` has a `py_` Rust name.
- Python exceptions use the project error conversion functions.

## Adapter implementation sequence

Use these phases to organize the work. They describe dependencies, not release gates. A
market-data-only adapter omits execution, and an adapter can complete one product before starting
another. Keep the capability matrix current throughout the work rather than waiting for the final
documentation phase. Omit phases and steps that do not apply to the adapter.

### Phase 0: Define scope

| Step | Component           | Work                                                                                                      |
| ---- | ------------------- | --------------------------------------------------------------------------------------------------------- |
| 0.1  | Capability matrix   | List the products, environments, account modes, data types, order types, and reports in scope.            |
| 0.2  | Venue constraints   | Record venue restrictions, unsupported capabilities, and testnet differences.                             |
| 0.3  | Protocol boundaries | Identify separate product APIs, public and private endpoints, and binary or JSON transports.              |
| 0.4  | Initial slice       | Choose the smallest slice that proves an end-to-end path.                                                 |
| 0.5  | Repository wiring   | Add the crate to the Rust workspace and test inventory, then add only the projection surfaces it exposes. |

**Exit**: The integration guide contains an initial capability matrix, known gaps, and a test plan.

### Phase 1: Build the protocol core

| Step | Component             | Work                                                                                                                         |
| ---- | --------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| 1.1  | HTTP error types      | Model transport, HTTP status, venue, parsing, and validation failures. Classify retryability when supported.                 |
| 1.2  | HTTP client           | Implement endpoint resolution and typed requests, plus credentials, signing, rate limits, retries, and pagination as needed. |
| 1.3  | HTTP API models       | Define typed requests and responses.                                                                                         |
| 1.4  | HTTP parsing          | Convert venue responses to domain types at deterministic boundaries in `http/parse.rs` or `common/parse.rs`.                 |
| 1.5  | WebSocket error types | Model connection, protocol, and parsing failures, plus authentication and command failures when applicable.                  |
| 1.6  | WebSocket client      | Implement lifecycle and shutdown, plus authentication, heartbeat, subscription state, and reconnection when applicable.      |
| 1.7  | WebSocket messages    | Define frames and messages. Include acknowledgements and venue errors as needed.                                             |
| 1.8  | WebSocket parsing     | Decode each frame once, convert domain events, and route data or execution messages by typed identity.                       |
| 1.9  | Protocol tests        | Prove fixtures, canonical requests, applicable signing vectors, lifecycle, and raw exchanges with mock peers.                |

Place the types from steps 1.3 and 1.7 as described in [Structure of an adapter](#structure-of-an-adapter).

**Exit**: The crate compiles, protocol fixtures parse, applicable signing vectors pass, and mock or
controlled requests complete any required authentication and exchange raw venue messages.

### Phase 2: Implement instruments

| Step | Component          | Work                                                                                                     |
| ---- | ------------------ | -------------------------------------------------------------------------------------------------------- |
| 2.1  | Instrument parsing | Parse every supported family with complete identity, precision, currency, and contract fields.           |
| 2.2  | Instrument loading | Load, filter, cache, and emit definitions at each parsing boundary that needs context.                   |
| 2.3  | Symbol mapping     | Define bidirectional venue symbol and `InstrumentId` conversion without collapsing distinct instruments. |
| 2.4  | Instrument updates | Implement fresh instrument requests and any supported definition or status updates.                      |

**Exit**: Distinct fixtures cover every supported instrument family, invalid definitions fail
clearly, and the data client emits or returns complete Nautilus instruments. Verify that live
changes follow the [instrument definition update contract](#instrument-definition-updates).

### Phase 3: Implement market data

Start with one public stream and one instrument before adding product or endpoint fan-out.

| Step | Component                | Work                                                                                                        |
| ---- | ------------------------ | ----------------------------------------------------------------------------------------------------------- |
| 3.1  | Public WebSocket streams | Subscribe and unsubscribe each advertised live data type while preserving subscription intent.              |
| 3.2  | Historical data requests | Request supported bars, trades, quotes, or order book snapshots with exact correlation and freshness rules. |
| 3.3  | Data client              | Implement `DataClient` requests, subscriptions, lifecycle, and complete `DataEvent` emission.               |
| 3.4  | Order book handling      | Preserve snapshot, incremental update, sequence, clear, and batch boundaries.                               |
| 3.5  | Stream recovery          | Handle malformed input, gaps, unsubscribe, disconnect, reconnect, and subscription replay.                  |

**Exit**: Unit and mock transport tests prove complete domain events for the supported request and
subscription matrix.

### Phase 4: Implement execution

Establish account state and reconciliation before enabling order flow.

| Step | Component              | Work                                                                                                         |
| ---- | ---------------------- | ------------------------------------------------------------------------------------------------------------ |
| 4.1  | Account bootstrap      | Establish account identity, initial account state, private subscriptions, and connected readiness.           |
| 4.2  | Reconciliation reports | Generate applicable order, fill, position, and mass-status reports at startup and on demand.                 |
| 4.3  | Basic order submission | Implement supported market and limit order submission with deterministic local validation.                   |
| 4.4  | Order modification     | Implement supported modify and cancel commands, including cancel-replace venue semantics.                    |
| 4.5  | Execution client       | Implement `ExecutionClient` commands, lifecycle, tracked and external routing, and ordered event emission.   |
| 4.6  | Outcome recovery       | Preserve unknown outcomes, deduplicate fills, and resolve state through streams, queries, or reconciliation. |

**Exit**: Mock transport tests cover every supported command, definitive rejection, uncertain
transmission, duplicate or out-of-order updates, and startup reconciliation.

### Phase 5: Add optional venue capabilities

Add these only after the base lifecycle is stable.

| Step | Component                  | Work                                                                                              |
| ---- | -------------------------- | ------------------------------------------------------------------------------------------------- |
| 5.1  | Advanced order types       | Add applicable conditional, stop, take-profit, trailing-stop, or other advanced orders.           |
| 5.2  | Batch operations           | Add batch submission, batch cancellation, and mass cancel with per-order result handling.         |
| 5.3  | Venue-specific data        | Add funding, greeks, liquidations, or venue extensions as separate capability slices.             |
| 5.4  | Product or endpoint splits | Split ownership only when protocol, authentication, quota, or recovery boundaries require it.     |
| 5.5  | Capability proof           | Add fixtures, functional tests, acceptance cases, and documented limitations for each capability. |

**Exit**: Each optional capability is independently testable and does not weaken the established
base paths.

### Phase 6: Complete factories and projection

| Step | Component             | Work                                                                                             |
| ---- | --------------------- | ------------------------------------------------------------------------------------------------ |
| 6.1  | Configuration structs | Finalize typed data and execution configs, defaults, environment fallback, and secret redaction. |
| 6.2  | Client factories      | Implement Rust factories with `CacheView` inputs and the data client clock.                      |
| 6.3  | PyO3 registration     | Register applicable factories and config extractors with the PyO3 registry.                      |
| 6.4  | Python package        | Add the public package and Python boundary tests for the capabilities exposed to Python.         |
| 6.5  | Generated stubs       | Add Rust stub metadata and regenerate the `.pyi` output with `make py-stubs`.                    |

**Exit**: Rust factory tests and PyO3 boundary tests pass, package imports resolve, and generated
output matches its Rust inputs.

### Phase 7: Prove conformance

| Step | Component              | Work                                                                                                   |
| ---- | ---------------------- | ------------------------------------------------------------------------------------------------------ |
| 7.1  | Rust unit tests        | Prove parsers, serializers, symbols, signatures, state transitions, and malformed input.               |
| 7.2  | Rust integration tests | Exercise public HTTP, WebSocket, data, and execution boundaries against deterministic mock transports. |
| 7.3  | Python boundary tests  | Prove imports, config extraction, factories, type conversion, and representative async calls.          |
| 7.4  | Acceptance tests       | Run every applicable `DataTester` and `ExecTester` case on testnet or a controlled account.            |
| 7.5  | Recovery tests         | Exercise connection failure, reconnect, shutdown, rate limits, and state recovery.                     |
| 7.6  | Specification gaps     | Record every skipped specification case with a venue or capability reason.                             |

**Exit**: The applicable data and execution testing specifications pass, and every advertised
capability has deterministic and venue evidence.

### Phase 8: Measure performance and robustness

| Step | Component            | Work                                                                                                      |
| ---- | -------------------- | --------------------------------------------------------------------------------------------------------- |
| 8.1  | Canonical benchmarks | Measure confirmed end-to-end data and execution hot paths with representative fixtures.                   |
| 8.2  | Microbenchmarks      | Isolate confirmed signing, hashing, authentication, codec, parsing, or serialization costs.               |
| 8.3  | Fuzz targets         | Fuzz untrusted parsing, decoding, normalization, signing, and encoding boundaries with realistic corpora. |
| 8.4  | Invariants           | Assert domain and protocol properties stronger than panic freedom.                                        |

**Exit**: Canonical benchmark and fuzz suites run with representative fixtures, documented
invariants, and no mandatory categories that the adapter does not use.

### Phase 9: Finish documentation and operations

| Step | Component           | Work                                                                                           |
| ---- | ------------------- | ---------------------------------------------------------------------------------------------- |
| 9.1  | Capability matrix   | Reconcile every support claim and exception with the tested implementation.                    |
| 9.2  | Integration guide   | Document credentials, config, limits, reconciliation, environment differences, and known gaps. |
| 9.3  | Tester entry points | Provide applicable Rust and Python data and execution testers with safe defaults.              |
| 9.4  | Operations          | Document recovery, troubleshooting, and any venue behavior an operator must understand.        |
| 9.5  | Final verification  | Verify links, generated output, examples, and the focused documentation checks.                |

For adapters with a public Python package, add an `automodule` page under `docs/api_reference/adapters/`
and list it in that directory's `index.md` toctree. Include public constants with `autodata`.

**Exit**: A user can configure, test, operate, and diagnose the adapter without reading its source.

## Rust adapter patterns

Repository-wide import policy applies to adapter code: import Nautilus types and use their short
names instead of fully qualifying them at call sites. The
[Nautilus conventions hook](https://github.com/nautechsystems/nautilus_trader/blob/develop/.pre-commit-hooks/check_nautilus_conventions.sh) enforces this
rule and documents its scoped exception marker.

### Configurations (`config.rs`)

Follow the shared [configuration guide](../concepts/configuration.md). In particular, Rust configs
use typed fields, strict Serde decoding, one source of truth for defaults, and `bon::Builder`.
Adapter configs then add only venue semantics:

- Use an enum for a closed set such as environment, product family, account mode, or endpoint.
- Use `Option<T>` only when absence has a distinct meaning, including runtime credential fallback.
- Keep data and execution config separate when their capabilities or credentials differ.
- Store fields that must not appear in `Debug` as `SecretString`. Derive `Debug` when each sensitive field
  uses a redacting type. Write a custom implementation only when either condition holds:

  - A field cannot use a redacting type.
  - The type needs more restrictive output.
- Keep Python config projection thin. It converts types and delegates to the Rust config.
- Reuse the established field name and unit when a setting applies: `transport_backend`, `http_timeout_secs`,
  `max_retries`, `retry_delay_initial_ms`, `retry_delay_max_ms`, and `update_instruments_interval_mins`.
  Document the value that disables an optional operation, because it differs between adapters.

Centralize default HTTP and WebSocket endpoint resolution so one environment selection cannot mix
live and test endpoints. Keep explicit URL overrides only where custom gateways, mock servers, or
venue deployments require them. Test every supported environment and any precedence between an
environment choice and an explicit override.

Lay out config fields in this order:

| Order | Field group                                | Placement rule                                                         |
| ----- | ------------------------------------------ | ---------------------------------------------------------------------- |
| 1     | Account identity, credentials, environment | Venue equivalents count: `network`, `deployment`, `region`.            |
| 2     | URL overrides                              | One contiguous block: `base_url_http` first, then each `base_url_ws*`. |
| 3     | `proxy_url`                                | Immediately after the URL block.                                       |
| 4     | Everything else                            | Timeouts, retries, venue-specific behavior.                            |

Resolve each `None` override to the environment default in a config method. Pass the resolved URL to the
client constructor. Constructors do not read the `Option` fields directly.

Keep the same relative order across struct fields, `bon::Builder` accessors, pyo3 getter lists, and Python
`__init__` signatures. **Published Python signatures** keep their positional order: append new parameters
without reordering existing ones, so a signature may lag the struct order. An intentional reorder is a
breaking change. Note it under Breaking Changes in `RELEASES.md`.

### Credentials and secret handling

When HTTP and WebSocket clients use the same key material, centralize credential handling in a type, commonly
under `common/credential.rs`. Keep configs as data transfer objects. Resolve credentials when you construct
the credential, factory, or client. Do not resolve credentials in Python wrappers or individual request
methods.

#### Classify sensitive values

Classify a value before choosing its type and diagnostic output. Apply the more restrictive rule
when a venue gives one value more than one role.

| Value class                  | Examples                                                                                                      | Diagnostic output                                                                              |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| Secret material              | Passwords, private keys, API secrets, passphrases, bearer and session tokens, refresh tokens, and signatures. | Always show `<redacted>`.                                                                      |
| Credential identity          | API keys, client IDs, usernames, and account identifiers used during authentication.                          | Redact by default. Use a masked API key only when operational correlation requires it.         |
| Secret-bearing location      | Proxy URLs, RPC URLs, request paths, and query parameters that can contain credentials.                       | Show at most a public origin (see below); redact the whole location when its origin is secret. |
| Deliberately public identity | Wallet addresses, vault addresses, and public account names that the venue exposes publicly.                  | Show only when the type and adapter contract deliberately classify the value as public.        |

An API key, username, or URL can be insufficient to authenticate by itself. Do not infer from this that it is
safe to print. Configs often cross logging, exception, and Python representation boundaries where partial
credential identity stays sensitive.

When the adapter classifies a URL's scheme, host, and port as public, diagnostics may show only that
origin. Omit user information, paths, queries, and fragments. If the origin itself contains a credential
identity, as some RPC URLs do, redact the whole URL with `SecretString` or `REDACTED`.

#### Use the common secret types

Use `nautilus_core::string::secret`, `nautilus_network`, and `zeroize` instead of defining adapter-local
redaction or zeroization conventions.

| Mechanism                          | Use                                                                                                                                   |
| ---------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| `SecretString`                     | Own a string that must zeroize on drop and render as `<redacted>` with `Debug`.                                                       |
| `ConnectionUrl`                    | Store a URL with a public origin; `Debug` shows that origin. Borrow the original value with `expose()` only where required.           |
| `url_origin`                       | Format the public HTTP or WebSocket origin of a URL, including compatible stored `String` fields; otherwise show `<redacted>`.        |
| `TransportError::redacted_message` | Keep a typed transport category, I/O kind, and HTTP rejection status while omitting arbitrary error payloads.                         |
| `REDACTED`                         | Replace an unconditional secret field in a custom `Debug` or `Display` implementation.                                                |
| `redact_option`                    | Preserve `Some` versus `None` while redacting an optional field in a custom `Debug`.                                                  |
| `mask_api_key`                     | Correlate an API key only through an explicit masked-identity method. Do not use it for secret material.                              |
| `Zeroizing<T>`                     | Bound the lifetime of an owned plaintext `String`, byte buffer, decoded key, canonical payload, or serialized authentication message. |
| `Zeroize` and `ZeroizeOnDrop`      | Clear secret-bearing fields in structs that cannot use `SecretString`, including byte arrays and signing types.                       |
| `zeroize_json_value`               | Clear owned strings in a mutable JSON value after serializing secret-bearing fields.                                                  |

#### Use `SecretString` safely

- Treat serialization as plaintext. `SecretString` uses the underlying string for wire-format
  compatibility, so never serialize a config, credential, or authentication model for diagnostics.
- Do not use ordinary `SecretString` equality to verify attacker-controlled secrets. It is not constant-time.
- Do not move secrets into `Box<str>` or `Box<[u8]>`. Shrinking spare capacity can reallocate the buffer
  and leave an unzeroized copy in freed memory. Use `SecretString` or `Zeroizing<Vec<u8>>`. The
  [Nautilus conventions hook](https://github.com/nautechsystems/nautilus_trader/blob/develop/.pre-commit-hooks/check_nautilus_conventions.sh)
  rejects these types in adapters. If the value is not a secret, or its buffer cannot shrink, add
  `// box-ok: <reason>` to the line, or alone on the line above.
- Before you build or decode a secret, allocate a zeroizing buffer with enough capacity for the full
  value. Growth can leave a partial copy in freed memory, and a decoder that returns its own buffer
  can drop partial output when it fails.
- Borrow plaintext through `expose_secret()` only at the signing, encoding, or transport boundary
  that needs it.
- Consume with `into_inner()` only to transfer ownership. If the receiving API requires `String`, create the
  final copy at the call boundary. Do not keep that copy in adapter code.
- If a function only reads the value, pass `&SecretString`. If the function keeps or consumes the value, pass
  it by value.
- Put secret-bearing fields in the authenticated wire model instead of creating a second model only
  to change `Debug`. Derive `Serialize` and derive `Debug` when every sensitive field redacts.
- Some credentials use byte arrays, signing keys, or other types that cannot store secret fields as
  `SecretString`. For these credentials, write a custom `Debug`.
- Avoid `Display` for secret-bearing types unless a caller requires it. Any implementation must
  redact secret material.

#### Resolve and share credentials

- Define environment variable names once and select them from typed environment and product values.
- Document the established environment variable names in the adapter's integration guide.
- Register every adapter environment variable in `scripts/strip-adapter-env.bash`. `make pre-flight`
  runs through that wrapper with all of them unset, so an unregistered variable can let a test pass
  locally while depending on ambient credentials.
- Resolve all fields as one credential set. Public clients may remain unauthenticated, but an
  authenticated client rejects an incomplete or invalid set before sending a request.
- Convert config and environment strings into zeroizing owners at the credential boundary. Do not
  retain a non-zeroizing plaintext copy in adapter state after conversion.
- Share credential storage across transports only when they use the same key material. Keep HTTP,
  WebSocket, and transaction signing methods separate when their canonical payloads differ.

#### Project credentials into Python

- Convert credential strings accepted by a Python constructor to `SecretString` at the Rust
  boundary.
- Apply the Rust `Debug` and `Display` redaction rules to Python `__repr__` and `__str__`.
- Expose only a presence check for secret material and secret-bearing locations, except for an
  existing endpoint URL getter required for caller compatibility. Keep that raw value out of diagnostics.
- Return credential identity, such as a username, only when an existing public API or another
  explicit caller needs it. Document the choice and keep the value out of diagnostics.
- Never expose passwords, private keys, API secrets, passphrases, tokens, or signatures through
  plaintext getters.

#### Bound plaintext lifetime

- Zeroize each owned plaintext allocation after its final use. This includes normalized and decoded keys,
  secret-bearing signing payloads, serialized authentication messages, encoded form values, and mutable
  request models.
- Prefer borrowed slices and existing zeroizing owners over intermediate `String` and `Vec<u8>`
  copies.
- Limit the guarantee to allocations the adapter owns. Serialization libraries, transports, TLS,
  and the operating system may make copies the adapter cannot reach.
- Keep plaintext lifetimes short. Do not promise process-wide or transport-wide erasure.

#### Redact diagnostics and transport errors

- Never include credentials, signatures, secret material, or secret-bearing URL components in errors
  or logs at any level. Show at most an origin classified as public under the location rule above.
- Log request metadata such as the method, field count, and byte lengths instead of credentials or
  authentication payloads. Shared transports log metadata rather than payload contents.
- Treat TRACE as developer-facing diagnostic output. Raw inbound payloads are allowed when their
  schema cannot contain credential material.
- Treat raw private-stream TRACE output as sensitive because it can disclose orders, balances,
  positions, and account identity. Redact it before sharing.
- Prefer metadata or a sanitized, bounded excerpt when either can diagnose the protocol.
- Clear mutable source models after serialization when they own another plaintext copy.
- Never log a raw authentication request or response, or any frame whose schema can contain secret
  material.

| Surface                      | Required handling                                                                                                | Boundary                                                               |
| ---------------------------- | ---------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------- |
| HTTP secret body             | Use `HttpClient::request_with_secret_body`.                                                                      | The client retains the zeroizing owner. Lower layers may copy it.      |
| HTTP path or `HashMap` query | Use `HttpClient::request`.                                                                                       | The client adds only the request origin as URL context.                |
| HTTP typed query             | Use `HttpClient::request_with_params`.                                                                           | The client adds only the request origin as URL context.                |
| HTTP secret origin           | Set `HttpClient::builder().redact_url(true)` for endpoints whose origin is secret.                               | The client adds no URL context.                                        |
| HTTP headers and proxy       | Create credential-bearing strings at the client boundary, avoid clones, and do not retain them in adapter state. | The shared client or transport may retain copies.                      |
| WebSocket authentication     | Keep fields and serialized frames in `SecretString`. Create the final `String` immediately before `send_text`.   | The shared client has no secret-owner-preserving send method.          |
| Unsupported combination      | Extend the common client instead of implementing adapter-local URL or error scrubbing.                           | The common API must define the resulting ownership and redaction rule. |

The HTTP URL policy controls the URL context added by `HttpClient`. Diagnostic messages from
lower layers are unchanged. For example, TLS certificate verification can include the hostname
in its errors and dependency logs, even when `redact_url(true)` is set.

:::warning[Disable redirects for authenticated requests]

Clients that send credentials or signed payloads must set `HttpRedirectPolicy::Reject`. Use an
equivalent no-redirect policy with other HTTP transports so redirects cannot forward credentials
or signed payloads to another destination.

:::

#### Verify credential handling

Test the secret-handling contract as well as successful authentication:

- Cover explicit values, environment fallback, incomplete credentials, and invalid credentials.
- Assert that config, credential, request, response, and client `Debug` output omits the exact input
  secrets. Test `Display` separately for every secret-bearing type that implements it.
- Assert that Python `__repr__` and `__str__` omit credential identity and secret material. Test
  presence checks and every deliberately exposed identity getter.
- Assert that serialization and transport preserve the exact wire value where the venue requires
  plaintext.
- Force transport failures for credential-bearing URLs and assert that both `Display` and `Debug`
  error output omit user information, path secrets, query secrets, and fragments. Assert that a
  permitted public origin remains visible; otherwise assert complete redaction.
- Use compile-time trait assertions for `Zeroize` or `ZeroizeOnDrop`, and test explicit clearing for
  mutable request and response models.
- Keep deterministic signature vectors so redaction and zeroization changes cannot alter signing
  bytes, field order, or encoding.

### Symbols and instrument identity

Separate venue symbols from Nautilus `InstrumentId` values. A symbol module commonly owns:

- Parsing and formatting venue symbols.
- Product or contract suffixes required for a unique Nautilus symbol.
- Validation of venue and product identity.
- Round-trip tests for supported forms and rejection tests for ambiguous forms.

Choose the mapping from the venue's identity scheme:

| Venue identity                                      | Nautilus representation                         | Example                                             |
| --------------------------------------------------- | ----------------------------------------------- | --------------------------------------------------- |
| Native symbol distinguishes the product             | Preserve the symbol and add the venue.          | `BTC-USDT-SWAP` -> `BTC-USDT-SWAP.OKX`.             |
| Raw symbol is reused across product families        | Add and validate a stable product suffix.       | Bybit linear `BTCUSDT` -> `BTCUSDT-LINEAR.BYBIT`.   |
| Nautilus and the venue use different contract marks | Implement both directions at one boundary.      | Binance USD-M `BTCUSDT` -> `BTCUSDT-PERP.BINANCE`.  |
| Transport casing differs from canonical identity    | Convert only when building the transport value. | Binance stream `BTCUSDT-PERP.BINANCE` -> `btcusdt`. |

The [`BybitSymbol`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/bybit/src/common/symbol.rs) wrapper and
[Binance symbol conversions](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/binance/src/common/symbol.rs) show the suffix
and bidirectional conversion patterns. Treat them as examples, not a shared suffix scheme.

Do not normalize distinct venue instruments to the same `InstrumentId`. Give test fixtures distinct
symbols, precisions, currencies, and contract fields so swaps and omissions fail visibly.

For every supported product family, test venue symbol -> `InstrumentId` -> venue symbol. Normalize
case once at the identity boundary and preserve venue-significant case elsewhere. When the mapping
requires a product marker, reject a missing or ambiguous marker before caching the instrument.

Construct instruments from current venue definitions. Validate required identity and precision
before caching or emission. Keep parsing functions deterministic and independent of live client
state where practical.

### Modeling venue payloads

Model the wire format, not an imagined stable subset:

- Use typed request and response structs for known fields.
- Use Serde aliases or custom deserializers only when supported payloads require them.
- Reject unknown values for closed sets whose meaning affects domain behavior.
- Preserve or explicitly classify unknown values for open venue sets that may expand without a
  protocol version change.
- Keep raw models separate from Nautilus domain objects. Convert at one auditable boundary.
- Pass required parsing context explicitly, including instrument precision, currencies, account
  identity, and `ts_init`. Keep live client state outside parsers.
- Treat missing, null, and empty values according to the venue schema. Do not collapse them into one
  fallback when they carry different meanings.
- Use the venue timestamp for `ts_event` when the payload supplies one. Use receipt time as event time
  only when the venue has no authoritative timestamp. Test that fallback.
- Assign `ts_init` from the adapter clock when the adapter receives or constructs the event. For
  historical market data rows, follow [Historical market data timestamps](#historical-market-data-timestamps).

Avoid permissive fallbacks that silently turn a new venue value into an existing semantic value.
Stable error handling is part of the parser contract.

#### Numeric precision

Deserialize prices, quantities, money, fees, and other discrete values as `Decimal`. Construct domain values
with `Price::from_decimal`, `Price::from_decimal_dp`, `Quantity::from_decimal`, `Quantity::from_decimal_dp`,
`Money::from_decimal`, or `Money::zero`. Never route wire values through `f64`. See [domain numeric
types](rust.md#domain-numeric-types).

Choose domain precision from the field contract, not incidental payload formatting:

| Field contract                                     | `"25.000"` result       | Conversion                                                          |
| -------------------------------------------------- | ----------------------- | ------------------------------------------------------------------- |
| Venue-declared scale is meaningful                 | `25.000` at precision 3 | Use `Price::from_decimal` or `Quantity::from_decimal`.              |
| Documented trailing zeros are non-semantic padding | `25` at precision 0     | Call `Decimal::normalize`, then use the scale-inferred constructor. |
| Instrument or currency precision governs the value | `25.00` at precision 2  | Use `Price::from_decimal_dp` or `Quantity::from_decimal_dp`.        |

Use instrument or currency precision for event and report values when available. A venue can send the same
value as `"25"`, `"25.0"`, or `"25.000"`. Do not infer precision per payload unless the adapter defines and
tests an explicit compatibility fallback. The declared-precision constructors apply banker's rounding when a
value has excess non-zero digits. If the field contract requires exact representation, validate round-trip
equality. During reconciliation, follow
[instrument resolution](#instrument-resolution-during-reconciliation) when precision metadata is
missing.

#### Venue enum fallbacks

Venues extend wire enums without notice: new order states, order types, and category codes appear in
production before clients update. Give each extensible venue enum a forward-compatible fallback variant with
`#[serde(other)]`. Use `Unknown` for venue states. Use `Other` for open value sets, such as types and
categories. Thus, one new value cannot fail deserialization of the message that carries it. Closed sets the
adapter defines stay strict.

The fallback changes where strictness lives, not whether it exists:

- Never panic on an unknown wire variant. The fallback keeps the connection and the sibling records in the
  same payload alive.
- Never map an unknown variant onto an existing domain value. Make the domain mapping fallible
  (`TryFrom`) so the fallback variant is rejected explicitly at the mapping boundary.
- Preserve safety-critical payload data even when a sibling classification is unmapped. If the order state or
  order type is unknown, the adapter must still parse and emit the fill. Fill fields carry their own prices,
  quantities, and fees.
- Skip only the unmappable classification and log a warning with the venue identifiers (order ID, instrument)
  needed to investigate. When the message carries no data worth preserving, fail the record explicitly instead
  of inventing a status. Reconciliation heals the gap when the order reaches a mapped state. An unmapped value
  fails the same way on the reconciliation path. Thus, treat the warning as the signal to add the mapping.

#### Separate authority from projections

An endpoint can return both authority evidence and data for a narrower read. The evidence establishes
permission or authorizes state mutation. For such endpoints, use separate response models.

| Boundary                   | Purpose                                                            | Validation                                                                                          | Meaning of success                                                           |
| -------------------------- | ------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------- |
| **Authoritative response** | Establish permission or authorize state mutation.                  | Requires all authoritative fields. Rejects legacy conflicts and semantic duplicates before mapping. | The response can support the authority decision it models.                   |
| **Narrow projection**      | Read a balance, health value, or metadata without using authority. | Decodes returned fields only. Its type cannot expose, grant, or infer omitted authority.            | Only the projected value. Omitted permission or account evidence is unknown. |

Use the projection when malformed authority fields must not block the narrower read. Keep the
authoritative model strict.

### Client traits and factories (`data.rs`, `execution.rs`, `factories.rs`)

The shared [`DataClient`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/clients/data.rs),
[`ExecutionClient`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/clients/execution.rs), and
[client factory](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/factories/client.rs) traits define the adapter boundary.
Implement the supported methods and leave unsupported capabilities explicit in the integration
guide.

The client traits use `#[async_trait(?Send)]`. Client objects are not intended to move across
threads and may hold non-`Send` Python state. Move owned, `Send` inputs into explicit runtime tasks
when asynchronous work must outlive a synchronous trait call.

#### Client naming and registration

Name each client family symmetrically:

- **Data**: `<Venue>DataClient`, `<Venue>DataClientConfig`, and `<Venue>DataClientFactory`.
- **Execution**: `<Venue>ExecutionClient`, `<Venue>ExecutionClientConfig`, and
  `<Venue>ExecutionClientFactory`.

Each factory consumes its corresponding client config directly. Do not add a separate factory config wrapper.
The live node passes its `LiveNodeConfig.trader_id` to execution factories, while venue-specific values such
as `account_id` belong on the execution client config.

Two trait methods control routing beyond a client's own venue:

- `DataClient::allows_implicit_default_routing`: a data client with no venue can become the engine's default
  route automatically. Return `false` to prevent that. A node can still select the client with `routing.default`.
- `ExecutionClient::handles_order_venue`: accepts only the client's own venue by default. Override it when the
  client venue names a routing provider rather than the instrument's exchange.

Within a Python module, order client-family `add_class` registrations alphabetically by exported
type name so the data and execution families remain grouped.

Do not prefix the ordinary client family with `Live`. A connected client is the default. Names such as
`SandboxExecutionClient` and `DatabentoHistoricalClient` identify alternate behavior. Retain `Live` only when
it distinguishes explicit runtime or protocol siblings. Runtime types such as `LiveNode`, `LiveClock`, and the
`Live*EngineConfig` family retain the qualifier.

Do not shorten `Execution` in public, project-owned PascalCase type names. Internal implementation
types may retain established `Exec` names. Also keep `Exec` where the
[general naming convention](coding_standards.md#naming-conventions) allows it, including venue
protocol terms such as `ExecType`. Name protocol-specific wire models after the venue concept, such
as `HyperliquidExchangeAction`. Preserve established public names, and apply this convention to new
APIs.

#### Factory inputs and cache ownership

Factories receive a downcast `ClientConfig` and a read-only
[`CacheView`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/cache/mod.rs). Data factories also receive the shared clock.
Use the view to resolve instruments and existing state. Engine cache writes stay in the engines:
emit domain events and reports instead of mutating the engine cache from an adapter. A private
protocol cache is valid when parsing, subscription replay, or response correlation needs it.

### Adapter-owned state

Choose collections from ownership and update behavior:

- Use a plain `AHashMap` or `AHashSet` for state owned by one task.
- Use `AtomicMap` or `AtomicSet` for read-heavy immutable snapshots with infrequent writes. Use `rcu` when
  writers can race. A separate load and store can lose another writer's update.
- Use `DashMap` or `DashSet` for independent keys that receive concurrent entry updates.

Adapters use these patterns in different combinations. Keep the collection behind the component that owns its
invariant instead of sharing it merely to avoid passing a message. Use `Ustr` for repeated protocol strings
when interning reduces allocation or comparison cost. Keep unique request IDs and short-lived payload text in
their natural types.

#### Common state names

Use these field names when adding or changing state with the corresponding role. Choose adapter-owned
collections according to the rules above and use shared types where the [shared baseline](#shared-baseline)
requires them. Qualify narrower roles, such as `pending_subscription_requests` for wire requests limited
to subscription changes. Use `pending_commands` when tracking one outstanding operation per order.

| Preferred name     | Tracks                                                                           | Key                               | Lifetime                                                                        |
| ------------------ | -------------------------------------------------------------------------------- | --------------------------------- | ------------------------------------------------------------------------------- |
| `book_sync`        | Snapshot acceptance, sequencing, and recovery in `BookSyncTracker`.              | Book, market, or venue stream ID. | While the book, market, or stream is tracked, including across reconnects.      |
| `subscriptions`    | Topic intent, confirmation, and reference counts in `SubscriptionState`.         | Stable topic key.                 | While desired or pending unsubscribe. Reconnect clears pending unsubscriptions. |
| `pending_requests` | Wire request metadata used to correlate a response.                              | Protocol request ID.              | Until the response is handled or the request is retired.                        |
| `pending_commands` | An outstanding order operation that can span several wire requests or updates.   | `ClientOrderId`.                  | Until the operation resolves.                                                   |
| `order_identities` | Stable routing fields for tracked orders (`OrderIdentity`).                      | `ClientOrderId`.                  | While the order can produce owned updates.                                      |
| `order_contexts`   | Order identity and submitted fields used to build later events (`OrderContext`). | Order ID used for lookup.         | While the order can produce owned updates.                                      |

See [Order book recovery](#order-book-recovery-ownership),
[Subscription management](#subscription-management), and
[Tracked and external execution updates](#tracked-and-external-execution-updates) for the lifecycle rules.

### Connection lifecycle (`connect`)

Treat each lifecycle method as a contract:

| Method       | Responsibility                                                                                               | Successful postcondition                                                           |
| ------------ | ------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------- |
| `start`      | Install local event plumbing and start client-owned background work.                                         | Local event paths exist before any task can publish.                               |
| `connect`    | Establish transports, authenticate, load required definitions or account state, and start stream processing. | Public commands can use the transport, and required bootstrap state is observable. |
| `disconnect` | Stop network work, close owned transports, release shared handles, and finish session tasks.                 | The client has ended its session and released its resources.                       |
| `stop`       | End client-owned work using an idempotent path.                                                              | Repeated teardown is safe.                                                         |
| `reset`      | Clear reconnectable caches, counters, cancellation state, and stale in-flight state.                         | A later start or connection does not inherit invalid session state.                |
| `dispose`    | Release background tasks, threads, and external handles.                                                     | No client-owned resource remains active.                                           |

#### Session ownership and readiness

Name the client-owned session flag `session_established`. Execution clients that use
`ExecutionClientCore` read it with `session_established()` and update it with
`set_session_established()` and `clear_session_established()`. The flag records successful session
startup and stays set while the client retains the session, including during a transient reconnect.
Name a flag that tracks current stream activity after the stream, such as `stream_active`.

Reconciliation and strategy startup use `DataClient::is_connected()` and
`ExecutionClient::is_connected()` as readiness signals. Live clients may report `true` only after
establishing a session and must report `false` after a successful `disconnect()`.

Adapters should base readiness on the transports the configured client needs. A transport-aware
check reports `false` while a required transport is down, reconnecting, or awaiting authentication.
A required transport pool must be nonempty, and every required member must be active.

Before `connect()` returns successfully, make the required bootstrap state observable:

- An execution client that emits initial account state asynchronously waits until the engine cache
  contains the account.
- Apply the same readiness rule to required instrument or stream bootstrap state.
- When transport connection completes before the socket becomes active, use a bounded
  `wait_until_active` step before subscribing or reporting readiness.

If a background task clears `session_established` or a stream activity flag on exit, order startup
so a later write cannot restore the flag for a stopped session. A startup acknowledgment describes
the session at the time it was sent. Before returning success, check that the same session still
owns live resources and that its transport and required bootstrap state are ready.

Guard repeated `connect()` calls with session ownership and task-group state where applicable.
Reuse an established session. If it is recovering, wait for readiness within the connection deadline
or return an error. A client can report `false` from `is_connected()` while it still owns resources.
Await a successful `disconnect()` to confirm teardown. Shared connections can stay open for other
clients. Return an error if teardown fails.

If connection fails after some resources start, clean up those resources. Leave the state consistent for retry
or disposal.

Check repeated `connect()`, transient reconnect, and completed teardown when updating an adapter's
readiness checks.

#### Current adapter behavior

Many adapters still report session ownership through `is_connected()`. Binance Spot execution can
return `true` while its private stream resubscribes and order submissions fail. The Python client
bridge reports completion of the connection hook. Databento reports the client session state.
For Databento to report per-feed readiness, it needs to track the required datasets.

During recovery, Bybit data can return successfully from a repeated `connect()` while
`is_connected()` still reports `false` for the reused session.

#### Execution event sender setup

For an execution client that uses
[`ExecutionEventEmitter`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/execution/emitter.rs), install the sender at both stages:

1. **Factory creation**: Resolve the sender with `try_get_exec_event_sender`. When it returns `Some`, install
   the sender in `create` before returning the client. `LiveNodeBuilder` binds the runner's senders to
   thread-local storage before it calls a registered factory. Thus, the sender is available in each factory.

   `None` means that the calling thread has no bound senders. This is expected in a factory unit test or a
   host that binds later. It is not a construction failure.
1. **Client start**: Unconditionally install the sender from `get_exec_event_sender` in `start`.
   `LiveNode` rebinds the runner's senders on the calling thread before starting clients, so this
   installation is authoritative. The emitter shares one sender slot across its clones, so it reaches
   every clone taken during construction, including those handed to client-owned tasks.

If a host calls a factory outside `LiveNodeBuilder`, it must bind the runner's senders on the client's thread
before `start`. `get_exec_event_sender` reads only the thread-local slot. It panics if nothing has bound that
slot.

A sender passed through the host's factory or client constructor reaches the emitter's shared slot through
`set_sender`. It does not populate the thread-local slot. Thus, constructor injection alone does not satisfy
the lookup.

Constructor injection stands alone only when the client's `start` accepts an already-installed
sender instead of performing the unconditional lookup. All emitter-backed execution clients in this
repository perform that lookup.

#### Bootstrap ordering

Connection code varies, but its dependencies do not. A data client typically:

1. Resolves the environment and validates any credentials needed during bootstrap.
1. Fetches required instrument definitions and populates parsing context.
1. Publishes definitions that the engine must observe before data arrives.
1. Starts the transport and waits for the command path to become active.
1. Subscribes or replays intent only after handler initialization.
1. Reports connected after the required engine and protocol state is ready.

An execution client typically:

1. Validates credentials, account identity, and required instrument context.
1. Establishes and authenticates the private transport.
1. Starts stream processing and subscriptions in an order that cannot lose acknowledgements or
   account updates.
1. Fetches and emits initial account state, or waits for an authoritative stream snapshot.
1. Waits for required account and instrument state to become observable to the engine.
1. Reports connected only after commands and reconciliation can run.

Treat these as dependency constraints, not required function names. A venue can combine or reorder
steps when tests prove the same postconditions. If any step fails after resources start, tear down
those resources before returning the error.

### Data client

Subscriptions express ongoing intent. Requests ask the provider for current or historical data.
Keep their freshness semantics distinct:

- An explicit instrument request fetches from the provider unless the API contract explicitly
  permits a cache result.
- Private caches can provide parsing context, but must not turn a new request into a stale response.
- Emit a response only for data that satisfies the request identity and filters.
- Preserve the request correlation ID and original parameters in response events.

The shared [`DataEvent`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/messages/mod.rs) envelope determines how data
enters the engine:

| Variant                                      | Use                                                            | Contract to preserve                                                                |
| -------------------------------------------- | -------------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| `DataEvent::Data(Data::Instrument(_))`       | Instrument definitions from bootstrap, requests, or updates.   | Preserve complete identity, precision, and venue timestamps when available.         |
| `DataEvent::Data(Data::InstrumentStatus(_))` | Trading or availability status changes.                        | Emit meaningful transitions rather than unchanged polling snapshots.                |
| `DataEvent::Data`                            | All typed data, including the payloads listed above and below. | Complete parsing and event boundary construction before emission.                   |
| `DataEvent::Response`                        | Results for current or historical data requests.               | Preserve request correlation, parameters, filters, and freshness semantics.         |
| `DataEvent::ResponseEnvelope`                | Split responses, or results with explicit source completion.   | Mark only the final envelope as completed.                                          |
| `DataEvent::RequestFailed`                   | Accepted requests that fail or are cancelled.                  | Preserve the request ID, the reason, and any usable partial response.               |
| `DataEvent::Data(Data::FundingRate(_))`      | Funding rate updates for derivatives.                          | Preserve the venue's effective or event time and instrument identity.               |
| `DataEvent::Data(Data::OptionGreeks(_))`     | Venue-provided option greeks.                                  | Preserve the source instrument and distinguish venue values from local calculation. |
| `DataEvent::DeFi`                            | Feature-gated decentralized finance data.                      | Emit only when the adapter and build expose the shared `defi` feature.              |

Publish typed data through the engine's data event path. Parse and validate before emission, and do not hold
mutable adapter state across downstream dispatch. A closed event receiver normally means that the engine is
stopping. Log the send failure. Let lifecycle teardown own recovery, rather than retrying the same event
indefinitely.

For order-book deltas, follow the
[delta flag and event boundary contract](../concepts/data/index.md#delta-flags-and-event-boundaries).
Each logical update ends with `F_LAST`. Snapshots use `F_SNAPSHOT` and end with `F_SNAPSHOT | F_LAST`,
including an empty snapshot represented only by `Clear`.

If a venue exposes instrument status only as a polled snapshot, compare it with the previous full snapshot.
Emit only the changes, not all the statuses again. Treat an instrument removed from the snapshot according to
the venue contract. Map removal to `NotAvailableForTrading` only when disappearance means the instrument is
unavailable. Update the full private cache even when emissions are filtered to active subscriptions.

When a subscription command for several instruments or bar types fails after the client accepted some of them,
return `SubscriptionError` with exactly the accepted members. The engine records those members as subscribed.
Acceptance means that the client took on the subscription, not that the venue acknowledged it.

#### Request completion

Complete every accepted request exactly once, with its original request ID. Until then, the requester and any
request group or pipeline that depends on the request keep waiting.

| Outcome                                     | Required action                                                                    |
| ------------------------------------------- | ---------------------------------------------------------------------------------- |
| The request method refuses the request      | Return `Err`. The data engine completes the request as failed, so emit no failure. |
| The provider confirms that no rows match    | Emit a successful response with an empty collection.                               |
| A requested single item does not exist      | Emit `DataEvent::RequestFailed`. A single-item response cannot be empty.           |
| Accepted work fails                         | Emit `DataEvent::RequestFailed`. Include any usable partial `DataResponse`.        |
| A client filter excludes the requested item | Emit `DataEvent::RequestFailed` with the reason.                                   |
| Shutdown cancels accepted work              | Emit `DataEvent::RequestFailed` for each open request while the receiver is open.  |

Logging an error does not complete a request. Never report a failure as an empty response, because the requester
cannot distinguish it from a range with no data.

**Use one completion point.** Make the request future return `anyhow::Result<DataResponse>`, and convert that
result to an event in one place. The request code can then use `?`, and no error path can log and return without
completing the request. Hyperliquid's
[`spawn_request`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/hyperliquid/src/data.rs)
is the reference implementation:

```rust
let tasks = self.pending_tasks.spawner()?;
let cancelled = tasks.cancellation_token();
let sender = self.data_sender.clone();

tasks.spawn(async move {
    let result = tokio::select! {
        biased;
        () = cancelled.cancelled() => Err(anyhow::anyhow!("{description} cancelled")),
        result = request => result,
    };

    let event = match result {
        Ok(response) => DataEvent::Response(response),
        Err(e) => DataEvent::RequestFailed(DataRequestFailed {
            request_id,
            reason: format!("{e:#}"),
            response: None,
        }),
    };

    if let Err(e) = sender.send(event) {
        log::error!("Failed to complete {description} {request_id}: {e}");
    }
})?;
```

Set `response` when the request collected usable rows before it failed.

**Choose the event, not the envelope.** The data engine wraps `Response` and `RequestFailed` in a completed
`DataResponseEnvelope` for the requester. Emit `DataEvent::ResponseEnvelope` directly only to split a response or
to certify source coverage. A plain `Response` completes the request without certifying coverage, and catalog
write-back requires a completed `ResponseEnvelope`. See [Data catalog](../concepts/data/catalog.md).

#### Historical market data timestamps

Set each historical row's `ts_init` to when the row becomes available on the replay timeline.

- Preserve the original receive time when the source records it.
- For trades without recorded receive time, use the venue event time.
- For completed candles without recorded receive time, use the exact close boundary. A candle's
  `ts_event` can still label its open. For example, a Deribit one-minute candle that opens at
  `08:30:00` has a `ts_init` of `08:31:00`.

Assign the response's `ts_init` from the adapter clock when constructing the response.

Test that a request made after the historical window delivers rows within the bounds in ascending
`ts_init` order. Include the aggregation result when the adapter supports historical aggregation.

### Instrument definition updates

**Fetch and parse.** Use the venue's definition stream when it provides usable updates. Use REST to
bootstrap, fill gaps after reconnect, or fetch a full definition when a partial update signals a
change. Poll when the venue lacks a usable definition stream. Keep fetching and parsing separate
from cache writes.

**Accept.** Use one acceptance path for bootstrap, streams, refreshes, and live requests. Validate and
merge partial definitions before applying them. Order updates per `InstrumentId` by a comparable venue
revision when available. If you order by `ts_init`, record it at REST request start or stream receipt.
Reject older definitions at the point of application, including after queueing.

**Update and publish.** Compare with the existing instrument cache. Install new or materially changed
definitions in the producing client's parser caches before emitting
`DataEvent::Data(Data::Instrument(_))`. For a parser in another task, use a shared cache snapshot or
confirm that it applied the update.

**Periodic refresh.** Skip unchanged definitions only if every cache can still reject stale
updates and subscribers can recover missed changes. Keep refresh timestamps needed to reject stale replies.
`InstrumentAny::same_definition` ignores `ts_event` and `ts_init`. Equality compares IDs only.

**Large instrument caches.**

- Merge each batch with one `AtomicMap::rcu` call per cache to avoid a map copy per insert.
  Reset collected results if a concurrent write triggers a retry. Publish after `rcu` returns.
- Use `store` for a full replacement when one writer owns the cache.
- For large, read-heavy caches that need individual updates, use `Arc<InstrumentAny>` if
  definitions are costly to clone. Map copies share the definitions. Borrow with `load().get()`.

**Apply in execution.** Execution clients with local instrument state own their subscriptions to
accepted definitions on the message bus. Use `get_instruments_pattern(venue)` for a single venue.
Multi-venue clients filter updates using their configured routes. Capture the adapter caches or
stream state in the handler so delivery can proceed while the client is busy. Subscribe before data
bootstrap or seed local state from the shared cache when subscribing later. Keep the
`InstrumentSubscription` guard on the adapter and drop it on teardown. If an execution client retains
instrument definitions after dropping its update subscription, refresh or reconcile those definitions
before reporting ready on restart. Apply updates to private-stream, order-handling, and report-parsing
lookups independently of strategy subscriptions. When recovery waits for registration, let a newer
accepted definition satisfy the wait if it provides the required metadata.

**Reply to requests.** Apply a definition fetched for live use only if it passes the freshness
checks above. Apply any accepted change before sending the correlated response. When the request
specifies a start or end, return the definitions in the correlated response and leave the live
instrument caches untouched.

**Stop or reset.** Cancel in-flight refreshes on shutdown and guard cache writes and publication
against reset.

Cover these cases in regression tests.

- **Live changes.** Test a new listing and a precision change without restarting. Verify that
  parsers use each definition and execution receives it.
- **Filtered refresh.** Verify that caches reject stale replies and restarted execution clients
  recover missed changes.
- **Late REST result.** Queue a newer stream update before the REST result and verify that every cache
  keeps the newer definition.
- **Reset during a fetch.** Verify that the result leaves the caches and event stream untouched.
- **Requests.** Change the venue definition between successive explicit requests and verify that
  the second response reflects the change.

### Order book recovery ownership

[`nautilus_live::book`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/book/mod.rs) provides shared recovery machinery. Keep
venue-specific book synchronization and recovery in each adapter's `src/book/`, with stream handlers
dispatching commands and frames.

#### Per-book sync

`BookSync` holds one book's phase (waiting for its first snapshot, synced at a venue position, or
recovering), its pending snapshot, and its recovery state. It performs no I/O, so the
[L0 property test](spec_data_testing.md#validation-levels) drives it through arbitrary schedules of
subscribes, snapshots, gaps, rejections, reconnects, and deadlines.

A book out of sync needs an owner: a running recovery or an armed snapshot deadline.
`BookSync::gap` requests recovery only when neither exists, and `BookSync::claim` admits one running
recovery at a time, so repeated gap reports cannot start competing recoveries. Arm a deadline only
where a monitor checks it, or the book keeps an owner that never acts. Stale-feed reports cover
every book that no running recovery owns.

- OKX, Polymarket, Binance, Hyperliquid, Bybit, AX Exchange, Coinbase, CoinAPI, Kalshi, and Kraken keep a
  `BookSync` per book.
- Deribit keeps a `BookSync` per exact wire channel.
- Derive keeps a `BookSync` per exact wire channel, shared by delta and depth consumers with matching arguments.
- Betfair keeps a `BookSync` per market, since it images whole markets.
- Lighter keeps a `BookRecoveryState` per book inside its handler-owned tracker.

#### Starting recovery

Recovery for a `BookSync` book moves through four steps, and a book can stop between any two:

1. **Mark**: `BookSync::gap` moves the book to `Recovering`, where it emits nothing.
1. **Request**: the same call returns `BookSequenceOutcome::Recover` only when no running recovery
   or armed snapshot deadline owns the book. A request grants no ownership, so later calls return
   `Recover` again until an episode is claimed.
1. **Claim**: `BookSync::claim` admits one episode, which then owns the book and retires any pending
   snapshot wait.
1. **Run**: the adapter spawns `BookRecovery::run` for the claimed episode in its task scope.

Binance claims in the same step that detects the gap: every diff for an unsynced book tries
`claim`, which refuses while an episode runs.

When recovery cannot start, keep the book able to ask again:

- Check what the replacement needs, such as a socket, channel, or token, before claiming. An early
  return then leaves the book unowned.
- Pass every incremental update for an unsynced book through `BookSync::gap`, including updates
  that arrive while it is already recovering. Suppressing an update on phase alone strands a book
  that nothing owns: its output stays dark until a snapshot happens to arrive.
- If the task scope refuses a claimed episode's task, cancel the episode. For example, use a drop guard on the
  episode's cancellation token. The task takes ownership of this guard. A running episode without a task owns
  the book and refuses each later claim.
- Start nothing after unsubscribe or shutdown. Removing the book cancels its episode, and a closed
  task scope refuses the task, so the drop guard cancels a late claim.

#### Recovery state and retry budgets

Keep one `BookRecoveryState` per subscribed book under the adapter's existing state lock or owning task. Store
it directly or inside the shared per-book `BookSync`. It admits one running recovery and cancels obsolete
work. A book never ends in a failed state.

`BookRecovery::run` owns replacement attempts, child cancellation tokens, snapshot waits, backoff, and retry
limits. It makes up to eight attempts in 180 seconds. After that budget, the retry interval doubles from one
minute to fifteen minutes. Retries continue until the book accepts a snapshot or the episode is cancelled. An
error that the classifier rejects moves directly to that interval.

Each attempt after the budget has a `max(snapshot_timeout, 60 seconds)` bound. Thus, a stalled write or a
disabled snapshot deadline cannot stop the retries. The adapter supplies the replacement operation and the
error classifier.

Keep a running invocation alive across reconnects so a reconnect can neither replenish the budget
nor abandon a replacement write. A reconnect never interrupts an attempt or shortens a backoff
inside the budget. It wakes an invocation that is waiting between attempts after its budget, so the
next attempt uses the new connection at once. A reconnect that lands during an attempt, or before
the budget runs out, instead ends the next wait between attempts after the budget.

#### Snapshot acceptance

A confirmed write alone never establishes a usable book. Coordinate replacement and acceptance in
this order:

1. Close `SnapshotGate` before replacement.
1. Open the gate at the point that suits the [recovery family](#venue-rules-and-shared-decisions):
   - Push: after the intended connection confirms the write that requests the snapshot. This is the subscription
     write, or the snapshot request when recovery keeps the active subscription. Betfair opens it earlier, as
     its venue rule states.
   - Pull: after the REST snapshot is validated against the buffered diffs.
1. Accept the snapshot under the same ownership boundary that starts recovery, then replace all
   levels, including for an empty snapshot.

`PendingSnapshot` cancels initial waits when the snapshot is accepted or the pending owner is removed.

#### Venue rules and shared decisions

The adapter owns sequencing, channel routing, wire commands, acknowledgement correlation, and
snapshot parsing. The shared types describe the result of validation and monitoring:

- `BookSequenceOutcome`: accept, suppress, or recover. Adapters retain their validation rules and
  gap diagnostics.
- `BookSyncSignal`: a stale feed or missing snapshot for one book.

Venue rules determine how each adapter replaces a book and which snapshots it accepts:

- **Lighter**: retains subscription generations and control-ack/typed-snapshot correlation.
- **OKX**: retains its documented
  [acknowledgement-correlation limits](../integrations/okx.md#snapshot-correlation-limitation).
- **Hyperliquid**: accepts every `l2Book` frame as a snapshot. With stale stream recovery enabled,
  its stream health monitor starts recovery for a stale delta book.
- **Betfair**: carries one market subscription per connection, so a replacement re-images every market.
  Recoveries join a pending image request rather than writing competing subscriptions. The gate opens once the
  replacement write is queued, or at once when a recovery joins a pending request. Reconnects resume synced
  books from the subscription's clocks.
- **AX Exchange**: accepts every L2 and L3 frame as a snapshot and keeps books across client reconnects,
  since its WebSocket client replays subscriptions on connect.
- **Coinbase**: checks one connection-wide `sequence_num` per envelope, so a gap marks every subscribed
  book. Replacement uses an unsubscribe/subscribe pair, since a duplicate subscribe sends no snapshot.
- **Derive**: accepts full snapshots only when their timestamps advance, retaining that floor across
  reconnects. Advancing empty snapshots count as updates. Replacement uses an unsubscribe/subscribe pair on
  the existing socket. See [Derive order book recovery](../integrations/derive.md#order-book-recovery) for
  timer defaults and the notification correlation limit.
- **Deribit**: tracks recovery by exact channel. Non-grouped channels sequence by
  `change_id`/`prev_change_id` and allow one interval per instrument per connection. Grouped
  channels stream standalone snapshots. Replacement uses an unsubscribe/subscribe pair on the
  existing socket. See
  [Deribit sequence gap recovery](../integrations/deribit.md#sequence-gap-recovery) for timer
  defaults and live validation.
- **Kraken**: replaces subscriptions with an unsubscribe/subscribe pair. Spot and live Futures match
  acknowledgements by request ID and queue all book commands and replay in connection order.
  A confirmed replay can satisfy an in-flight recovery. Demo Futures matches by feed and product,
  binds writes to the observed connection, and confirms each transition before proceeding. See
  [Kraken order book recovery](../integrations/kraken.md#order-book-recovery) for defaults and validation.

Adapters fall into two recovery families, which determine the oracle a stress harness can use:

- Push (OKX, Polymarket, Lighter, Hyperliquid, Bybit, Betfair, AX Exchange, Derive, Deribit, Kraken,
  Coinbase, CoinAPI, Kalshi): the venue stream delivers the snapshot. A replacement resubscribes, except on
  Kalshi, where it requests a snapshot on the active subscription.
- Pull (Binance): diff streams stay subscribed. A replacement fetches a REST snapshot, and the
  adapter accepts it only when the buffered diffs continue from its `lastUpdateId` without a gap.

#### Task lifetime and cancellation

Run asynchronous work inside the client's task scope or handler-owned futures. The handler must
continue draining commands and frames while writes wait, allowing unsubscribe, shutdown, and
recovery deadlines to cancel obsolete operations.

#### Naming and configuration

Adapters implementing this machinery share names and tuning so operators move between venues
without relearning behavior:

- Keep book sync state in `src/book/sync.rs` behind `BookSyncTracker`.
- Wait for snapshots with `book_snapshot_timeout_secs`, defaulting to the shared
  `DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS` (10 seconds) in `nautilus_live::book`. The value stays tunable per
  deployment.
- Treat a zero timeout as disabled snapshot deadlines on all wait paths. This includes adapter-owned sends and
  snapshot waits outside the shared runner. Without a deadline, those waits resolve only on cancellation. The
  shared runner still bounds recovery by its 180-second initial budget and by one-minute attempts after it.
- Keep the live stress harness at `tests/stress/book_stress.rs` as the `<venue>-book-stress` test
  target. The [order book sync conformance](spec_data_testing.md#order-book-sync-conformance)
  specification defines the contract it checks and the faults it forces.

## Execution client

Execution clients translate commands, preserve order identity, publish account state, and generate
reports for reconciliation. They must support these boundaries consistently:

- Validate deterministic local constraints before submission.
- Emit `OrderSubmitted` only when the command enters the adapter's submission path.
- Correlate venue responses and stream updates to the correct client and venue order IDs.
- Emit balances and margins with the account type and base currency used by the factory.
- Generate order, fill, position, and mass-status reports from venue state for reconciliation.
- Release shared clock, cache, or account borrows before publishing account state because
  subscribers may access the same state synchronously.

Keep deterministic adapter-specific checks in one `validate_order` function that returns
`OrderDeniedReason`. Call it before emitting `OrderSubmitted` from single-order and order-list
submission paths.

Do not infer support from a venue API alone. Implement and test the Nautilus command and event
semantics, then advertise the capability.

### Reconciliation reports

Reconciliation reads venue state through five
[`ExecutionClient`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/clients/execution.rs) report methods. They return
reports rather than emitting order events, leaving the execution engine to decide what a difference
between cached state and venue state means.

| Method                             | Produces                                                                                                                                      | Driven by                                                            |
| ---------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------- |
| `generate_order_status_report`     | One optional [`OrderStatusReport`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/model/src/reports/order.rs).         | A targeted probe for one order the open-order check left unresolved. |
| `generate_order_status_reports`    | [`OrderStatusReport`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/model/src/reports/order.rs) values.               | Mass status and the periodic open-order check.                       |
| `generate_fill_reports`            | [`FillReport`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/model/src/reports/fill.rs) values.                       | Mass status.                                                         |
| `generate_position_status_reports` | [`PositionStatusReport`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/model/src/reports/position.rs) values.         | Mass status and the periodic position check.                         |
| `generate_mass_status`             | One optional [`ExecutionMassStatus`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/model/src/reports/mass_status.rs). | Startup reconciliation, once per execution client.                   |

[Execution reconciliation](../concepts/execution/reconciliation.md) documents what the engine does with these
reports, including the startup procedure, the runtime checks that drive the periodic and targeted
requests, and their retry and throttling rules. Cases TC-E84 to TC-E87 and TC-E101 in the
[execution testing specification](spec_exec_testing.md) exercise startup reconciliation against a
venue. Cases TC-E88 and TC-E89 use deterministic fixtures to exercise REST and private-stream
commission failure.

#### Startup mass status

`generate_mass_status` runs once per execution client before trading starts. Its default
implementation:

- Composes the three bulk methods concurrently from one `ts_init`.
- Derives each command's `start` from `lookback_mins`.
- Requests full order history with `open_only=false`.

Implementing the bulk methods is therefore enough for startup. Override the composition when the
client declares a history bound, as described in
[bounded mass-status reports](#bounded-mass-status-reports), or when it does not use the realtime clock.

Returning `Ok(None)` logs a warning and leaves that client unreconciled. An error fails startup.

#### Mass-status order evidence

Give each fill report order evidence from one of these sources:

- An order report for its venue order ID in the same mass status.
- An order that the cache already holds.

Reconciliation drops a fill group with neither and logs a warning, except when the group's fills carry a
`venue_position_id`. For that exception, reconciliation builds the order when `generate_missing_orders` is
enabled and skips it otherwise.

Thus, a mass status with only open orders loses fills for closed orders that the cache does not contain.
Examples include orders placed outside the node or before a restart without a persisted cache.

If the venue has no queryable order record, build a `FILLED` order report from its fills. Examples include
venues without closed-order history, block-trade fills, and settlement fills that are not
[native settlement receipts](#settlement-and-delivery-evidence). Withhold the fills instead when
applying them would misstate a position, for example when they miss balance changes made without a trade.

When an open order that the cache does not hold has several venue order IDs, for example after replacements, return
its ID history from `ExecutionClient::venue_order_ids`. Startup reconciliation then treats the reports as one order.
Leave out orders that are cached or whose venue order IDs are already indexed. The trait documentation defines
what each history must prove.

#### Settlement and delivery evidence

Settlement covers either every account that holds the instrument or one account. Never invent an order to carry
it. See [Settlement at contract expiration](../concepts/positions.md#settlement-at-contract-expiration).

When the venue's resolution alone is enough to settle a binary option for every holder, emit an `InstrumentClose`
of type `ContractExpired` from it. Polymarket uses this form. If the engine accepts the venue's native settlement
receipts, as it does for Hyperliquid, report those instead: they supply the settled quantity and commission,
which a close lacks.

For one account, report settlement from the account evidence that the venue supplies. Never infer it from an
absent position or a public settlement price alone. The execution engine accepts account evidence only for the
venues and instruments named here, so another venue needs engine support first:

- **Native settlement receipt**: Set `FillReport.is_settlement` when one receipt settles the account's entire
  position in the instrument. `ExecutionMassStatus::add_fill_reports` separates these receipts from order
  fills, so they need no order evidence. The engine accepts them for Hyperliquid binary options.
- **Option delivery**: Attach `OptionDelivery` values with `ExecutionMassStatus::set_option_deliveries`. Each
  value carries the contract-expiration close and the signed quantity that the venue delivered for the
  account. The engine accepts them for cached Deribit crypto options when the close's `ts_event` equals the
  option's expiration.

When the venue closes expiring positions itself, as the sandbox does with expiration fills, return `true` from
`ExecutionClient::settles_contract_expirations`. The execution engine then does not apply `InstrumentClose`
settlement for that venue.

#### Position report entry averages

Pass the venue's average entry price through unrounded as `avg_px_open`, and state how
reconciliation may use it:

- Nautilus computes a quantity-weighted average of opening fills. For non-premium inverse instruments
  it uses the harmonic mean. Reductions preserve the average and reversals reset it. Keep the defaults
  when the venue follows those rules.
- Call `with_avg_px_open_reconciliation(AvgPxReconciliation::OpeningOnly)` when the venue computes
  the average another way, such as over FIFO lots. Reconciliation then uses it only to open a
  position from flat and never compares it with the cached average.
- Call `with_avg_px_open_precision(precision)` when the venue rounds or truncates the average. Comparisons
  then allow one unit at that precision. Quantity matching is unchanged. Drop the marker when the adapter
  replaces the average with an exact value.

[Reported entry averages](../concepts/execution/reconciliation.md#reported-entry-averages) describes
each effect.

#### Mass-status timestamp contract

`ExecutionMassStatus.ts_init` marks the start of snapshot collection. For every producer,
including reconnect snapshots and custom `generate_mass_status` implementations:

- **Capture before collection**: Read the adapter's local clock before the first request,
  cache read, or concurrent collection task.
- **Use a consistent clock**: Use the same local clock as execution fill and fill-void
  initialization timestamps. Never substitute a venue timestamp or zero.
- **Preserve the boundary**: Keep that value through snapshot construction and publication.
  Neither completion time nor individual report timestamps replace it.

Runtime reconciliation skips an order snapshot when a cached fill or fill void has `ts_init`
at or after this boundary. Companion trades still process normally.

Incorrect timestamps change reconciliation behavior:

- A **completion timestamp** can make an older snapshot appear newer than an overlapping fill,
  causing the engine to void that fill incorrectly.
- A **zero timestamp** can suppress legitimate snapshot corrections indefinitely.

For custom producers, delay a report response. Assert that the mass-status timestamp is captured before
collection starts. Assert that the timestamp stays unchanged when collection finishes.

See [Snapshot freshness and fill corrections](../concepts/execution/reconciliation.md#snapshot-freshness-and-fill-corrections)
for the startup distinction and limits when venue state is already stale.

#### Bulk report filters

The bulk methods take a filter command carrying `instrument_id`, `start`, and `end`, plus
`open_only` for order reports and `venue_order_id` for fill reports. Apply every filter the venue
endpoint supports and complete the rest locally:

- `open_only` separates the currently open orders a periodic check needs from the history a mass status needs.
  For `open_only`, keep reports whose status is open **or** in-flight, not open alone. A venue reports an
  order as `SUBMITTED` if it holds the order but has not acknowledged it. This status is in-flight, not open.
- Apply `start` and `end` only to closed reports. An order working at the venue is authoritative, regardless
  of how long it has rested without an update.
- Test a report for a terminal status with `is_closed()`, never `!is_open()`, which classifies
  `SUBMITTED` as terminal.

Log report counts at the command's `log_receipt_level` so periodic checks stay at debug while mass
status logs at info.

Fail report requests when a required active-order source fails or an in-scope active row cannot be parsed
or mapped. Apply this rule to startup mass status and to periodic checks with either value of
`open_check_open_only`. Active rows remain authoritative when a history endpoint returns them.

Periodic full-history checks may preserve successful reports after a historical failure only when active-order
coverage succeeds. Log the historical failure because these results carry no completeness marker.

If a periodic check request fails, the engine marks that client failed for the cycle. It stops inferring
absence for the orders and positions that the client covers. Returning an error is therefore safer than
returning an empty set.

The default `generate_position_status_reports` returns `Ok(Vec::new())`, and
`provides_bulk_position_coverage` defaults to `true`. Return `false` for instruments whose positions
the adapter does not report or whose bulk endpoint can omit open positions. When every responsible
client reports successfully and declares coverage for the instrument, the runtime check can treat an
omitted position as flat for that account.
See [Missing position reports](../concepts/execution/reconciliation_runtime.md#missing-position-reports).

#### Single-order probes

`generate_order_status_report` resolves a single order. After the missing-order retry budget, the engine
issues it in both open-only and full-history checks. Open-only missing checks skip orders owned by in-flight
recovery. The command carries the queried `instrument_id` and `client_order_id`, plus `venue_order_id` when
the order has one, so support a lookup that has no venue identifier yet. The engine discards a report whose
identity does not match the query.

Distinguish absence from failure in that probe:

- `Ok(Some(report))` provides status and filled quantity to reconcile, in either mode. Companion fill reports
  supply the executions. The engine also applies reports the adapter infers from absence.
- Return `Ok(None)` only when the lookup succeeds and finds no matching order. Open-only checks keep
  the order open. In full-history mode, a negative lookup from every responsible client can close an
  eligible order locally. The venue outcome remains unknown. Retained submissions and pending cancels
  or updates stay unresolved. See [Order status outcomes](../concepts/execution/reconciliation_runtime.md#order-status-outcomes).
- Return an error when the lookup fails or its response cannot establish whether a matching order was
  found. Incomplete coverage defers missing-order resolution to a later check.

A failed lookup returned as `Ok(None)` can reject or cancel an order that is live at the venue in full-history
mode. The trait default returns `Ok(None)` after logging that the handler is not implemented. Implement this
method to support missing-order recovery; a working `query_order` handler alone does not provide it.

Return `false` from `ExecutionClient::supports_order_status_query` for each instrument whose orders this method
cannot look up. Periodic open-order checks then skip missing-order retries and targeted queries for the orders
that the client owns on that instrument. The node still requests bulk reports.

#### Venue-specific tolerances

Keep the defaults of these `ExecutionClient` methods unless venue semantics require an override:

- `position_reconciliation_tolerance`: the largest absolute position difference that reconciliation accepts.
  The default is `0.00000001`.
- `allows_reconciliation_overfill`: whether reconciliation can raise an order's quantity so that a fill
  applies. The default is `false`. Return `true` only for an order and fill that venue evidence proves valid,
  and do not change client state in the override.

#### Shared reconciliation changes

The execution engine and the live `ExecutionManager` apply all adapters' reports through the same code. Thus,
changes to shared execution or reconciliation logic change behavior for all venues at once. Assess such a
change against each adapter with an execution client, not only the venue that motivated it. For each adapter,
check the report fields the change relies on, for example:

- The time `OrderStatusReport.ts_accepted` carries: the venue's acceptance time, its last update
  time, or a local timestamp. A last update or local time can place an order's acceptance after its
  own fills.
- The time that `OrderStatusReport.ts_last` carries for a closed order: its close time or an earlier time,
  such as creation. An earlier time can place a cancellation before the order's own fills.
- Whether fill reports carry the same `venue_order_id` as the order report for the same order.
- Whether one client order can carry more than one venue order ID in a single mass status, for
  example after a price replacement.
- Whether mass status includes closed orders or only open ones.

Classify each adapter as helped, unaffected, or at risk. Cite the code that decides the classification.
Include the result in the pull request description.

### Commission failure handling

Commission is part of a fill's economic record. Calculate it with exact decimal arithmetic, then
construct the venue currency's [`Money`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/model/src/types/money.rs) value. The shared
`ExecutionClient::calculate_commission` hook distinguishes these outcomes:

| Result                 | Meaning                                                                                  |
| ---------------------- | ---------------------------------------------------------------------------------------- |
| `Ok(Some(commission))` | The venue formula applies and produces a representable commission. Use that exact value. |
| `Ok(None)`             | The adapter has no venue override. The caller may use the generic commission formula.    |
| `Err(error)`           | The venue formula applies but cannot produce a representable value. Fail closed.         |

Never replace `Err(error)` with zero commission or the generic formula. That substitution records a
confirmed trade with economics the venue did not report.

#### REST report construction

Commission construction belongs to the REST report request. If commission construction fails for a required
fill, return an error from the affected request:

- The direct fill report request.
- Targeted recovery.
- Complete mass status.

Never drop the fill, return a partial mass status, or mark a bounded report set incomplete for this
failure. Otherwise, an order or position report can cause the engine to infer the same quantity
without its venue commission.

During startup, the error prevents the node from starting and leaves that client's mass status
unapplied. Periodic and targeted reconciliation defer the affected work until a later cycle.

#### Inferred fills

Adapters that require venue trade IDs and fees for every order execution return `true` from
`ExecutionClient::requires_authoritative_fills`. Order statuses then leave missing fills and dependent
status transitions pending until private updates or reconciliation supply venue fills. The default is
`false`. Position-only synthetic corrections are unaffected.

Call `ExecutionClient::calculate_commission` for every adapter-backed inferred fill: external and cached
orders, continuous reconciliation, and targeted order recovery. If commission calculation fails, the
engine may apply valid explicit fills, but it leaves the residual inferred quantity and dependent
terminal transition pending.

For an external order, calculate commission before a cache or event transition could prevent a retry. If the
responsible execution client is unavailable, defer the inferred fill. Do not treat that missing client as an
`Ok(None)` response.

Pass the same quantity, price, and liquidity side as the inferred-fill event. A cached order can have prior
fills. For such an order, calculate commission from the unbooked incremental quantity's back-solved price. Do
not use the venue report's cumulative average price for that commission.

A position-only synthetic correction has no underlying trade evidence and may leave commission unspecified. Do
not present an aggregate or generic value as the exact commission for that unknown fill. This case is distinct
from a failed venue calculation.

#### WebSocket trade processing

Process each WebSocket trade atomically. Construct all owned maker and taker fill reports before any of these
actions:

- Emission of a report.
- Mutation of fill trackers.
- Consumption of the trade's deduplication key.

Consume the key only after all reports route successfully.

On failure, log the error and leave the trade unprocessed. Do not confirm or terminalize the affected orders
or mark them permanently unreconcilable. A duplicate or reconnect replay can retry the trade. Scheduled REST
reconciliation stays the authoritative recovery path. The WebSocket handler does not start an immediate REST
request.

Polymarket instead quarantines invalid trades and immediately starts targeted REST resolution;
repaired WebSocket replays remain quarantined. Apply its
[TC-E89 exception](spec_exec_testing.md#tc-e89-websocket-commission-failure) for recovery and deduplication.

### Bounded mass-status reports

When an execution client applies a lower time bound to historical reconciliation reports, record
the contract with `ExecutionMassStatus::set_report_window(Some(lookback_start),
reports_complete)`. Capture one cutoff for the mass-status request and use it for every historical
order and fill query. A moving cutoff can omit records at different boundaries and produce a report
set that never existed at the venue.

Set `reports_complete=true` only when both conditions hold:

- All sources necessary to interpret the bounded history completed.
- All required records were parsed, mapped, and linked to their orders.

Require complete [active-order coverage](#bulk-report-filters) even when bounded history is incomplete.
If active-order coverage succeeds, a failed required historical source, historical row that cannot be parsed
or mapped, or historical fill without its required order report makes the bounded history incomplete.
Preserve successful legs and authoritative active orders, but do not represent a failed
historical query as a successful empty result.

Commission construction is an exception to partial bounded history. Follow
[commission failure handling](#commission-failure-handling) and fail the report request instead of
returning a set that omits the affected fill.

:::danger[Position report parsing is market exposure]
**Parse position reports exactly. The engine treats each explicit report as the position, then
aligns to it within reconciliation tolerances or fails closed.** A wrong quantity, a wrong side,
a dropped row, or an invented flat becomes exposure a strategy will trade.

By default the engine generates the orders and fills required to reach the report you emit. It
cannot recover a position fact you dropped or invented.

Emit a report only for a fact the venue stated:

- Open quantity and direction, as an open report
- No position, as an explicit flat report, and only after coverage proves that position is flat

Do not emit a report for:

- An omitted instrument without authoritative coverage
- A null quantity
- An unparsed row
- A venue that does not publish positions

Dropping a reported zero or flat, or inventing a zero without authoritative coverage, is an adapter coding
error. A complete venue snapshot can establish flat only when its documented coverage includes the position. A
missing or failed response cannot.
:::

When positions come from a cached stream, absence proves flat only when a complete snapshot from
the current connection epoch positively covers that instrument. Invalidate snapshot coverage on
reconnect, and keep a row uncovered when it could not be parsed or mapped. Emit an explicit flat
report for an absent touched instrument only after that coverage is established.

Preserve stable venue order and trade identities across live dispatch and mass status. Include client order
linkage where the venue supplies it. Include `venue_position_id` where the venue supplies it. These fields let
the execution engine distinguish a coherent lifecycle from ambiguous history. See
[Bounded history safety](../concepts/execution/reconciliation.md#bounded-history-safety) for the engine's
economic application rules.

### Instrument resolution during reconciliation

Report generation resolves each record's instrument to parse venue payloads at the correct price and size
precision. Resolve it from the adapter's active instrument cache, which the client populates during connect
and maintains with accepted live definitions. Classify a miss by whether the record was in scope.

Do not request an instrument from the venue while generating reports:

- Per-record requests multiply the bulk queries that startup reconciliation already issues against
  the venue's rate limits.
- Hidden requests make reconciliation timing and results irreproducible.
- A failed request cannot be distinguished from an instrument the venue does not have.
- Startup reconciliation leaves instrument events emitted during report generation queued until it
  finishes, so it applies the reports without those instruments.

Load what the adapter needs during connect instead.

An in-scope record whose instrument is missing is never dropped silently. The engine cannot distinguish a
discarded open order report from an order that the venue did not have. Thus, it resolves a live order as
missing at the venue. Scope decides whether a miss is expected, so evaluate it before classifying the record:

| Record                                         | Outcome                                 | Report set                         |
| ---------------------------------------------- | --------------------------------------- | ---------------------------------- |
| Out of scope for `load_ids`                    | Log at debug and drop                   | Unaffected                         |
| In scope, open order or position status report | Return an error from the report request | Not returned                       |
| In scope, closed or historical record          | Log a warning naming the instrument     | Incomplete when history is bounded |

`InstrumentProviderConfig.load_ids` defines that scope. If it names an explicit set, records for instruments
outside that set are expected absences, not errors. Thus, a node scoped to one instrument does not fail or
warn when the venue returns records for other instruments.

Historical queries routinely reach past the loaded instrument set because expiries retire
instruments that earlier fills still reference. Failing a bounded-history query for one expired
instrument would withhold every other record it returned, so record incompleteness through
`set_report_window`.

**Position effects**:

- Incompleteness does not veto an explicit position report.
- A bounded fill from incomplete history for an instrument with no explicit position report does not change
  a position.
- Emit an explicit flat report only when coverage proves the venue has no position. Do not omit the
  row and expect the engine to infer flat.

The execution manager filters reports by `reconciliation_instrument_ids` after receiving them.
At startup, the node also passes the list to `ExecutionClient::generate_startup_mass_status`.
Adapters can apply the scope during report collection. An empty list includes all instruments.
Use the instrument provider configuration to control which instruments the adapter loads.

#### Load account instruments during connect

The data client loads instruments by its discovery settings, which can exclude instruments that the account
holds. Startup reconciliation skips orders and fills whose instrument is not in the cache. To cover open
orders and positions outside discovery, load their instruments in the execution client's `connect`:

1. Read the account's open orders and positions, and apply the same scope rules as report generation.
1. Collect the in-scope records whose instruments the client has not loaded.
1. Request their definitions in bounded batches by identity, such as market or contract ID. Do not request
   one definition per record.
1. Add the definitions to the client's own lookups. Then emit each one as
   `DataEvent::Data(Data::Instrument(_))` through the data event sender.

Execution clients have a read-only cache view, so emit definitions instead of writing them to the cache.
`LiveNode::run()` buffers data events while execution clients connect. After every execution client connects,
it applies the buffered events to the cache and then runs startup reconciliation, so each instrument emitted
during `connect` is in the cache before the engine applies reports. Return from `connect` without waiting for
the cache to contain an emitted instrument: the node applies buffered events only after `connect` returns, so
the wait cannot succeed.

- **Publication**: The data engine publishes emitted instruments to instrument subscribers. Do not subscribe
  to market data for them, and expect strategies to apply their own entry scope.
- **Failures**: A failed lookup need not fail `connect`. Bound the lookup well below the node's connection
  timeout, which also covers data client connection, and log a warning on failure or expiry. Report
  generation still applies the scope rules above to the missing instrument.
- **Timing**: The lookup sees only records that exist at connect. A later record whose instrument is not
  loaded is a miss like any other.
- **Examples**: [Polymarket](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/polymarket/src/execution/lifecycle.rs) loads wallet
  instruments from Gamma, and
  [Interactive Brokers](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/interactive_brokers/src/execution/order_state.rs) publishes
  position instruments.

### Tracked and external execution updates

Route execution updates according to order ownership, independent of the dispatch module layout:

- For an order submitted and tracked by this client, emit typed order events through the normal
  order state machine until its terminal lifecycle outcome. Route later new fill evidence through
  report recovery.
- For an untracked or external order, emit `OrderStatusReport` and `FillReport` values. These reports let the
  execution engine reconcile or create the external order.

Do not invent strategy or client identity for an untracked order. Preserve available venue
identity in the report and let the engine apply
[external order ownership](../concepts/execution/reconciliation.md#external-order-creation). The adapter may use
any state structure that proves this routing decision.

Model tracked ownership with two conceptual layers:

- **Order identity** contains the stable fields that associate an update with the submitted order:
  client order ID, strategy, instrument, side, and order type.
- **Order context** combines that identity with the submitted order shape. The shape supplies the fields
  necessary to construct later events without access to the engine cache. These fields include quantity, price
  and trigger details, time in force, and execution flags.

Keep venue order bindings, request correlation, cumulative fills, and replace state in adapter-owned
context around that common surface.

[`OrderIdentity` and `OrderContext`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/execution/context.rs) provide that
surface. Start from them, and keep an adapter-local structure only where it proves the same routing
decision.

Register the order context before sending or spawning work that can produce an inbound update.
Restore context for active local orders before processing their live updates, and retain it while
the order can still produce owned updates. Do not evict active context merely to bound replay state.

Make every execution update take one explicit route:

| Route      | Evidence                                                           | Result                                                         |
| ---------- | ------------------------------------------------------------------ | -------------------------------------------------------------- |
| Tracked    | Active, submission-pending, or venue-filled pending order context. | Emit, deduplicate, or safely defer typed order events.         |
| External   | No tracked, pending, or terminal ownership exists.                 | Forward reports for reconciliation or external order creation. |
| Recovered  | Terminal ownership after a lifecycle outcome.                      | Emit a `FillReport` with retained client identity.             |
| Suppressed | The update is proven duplicated, stale, or superseded.             | Emit neither an event nor a report.                            |

Missing tracked metadata, a parse failure, or an unresolved venue binding does not prove that an
update is external. A tracked status with no corresponding Nautilus lifecycle event is a tracked
no-op or deferred update unless the adapter documents and tests a report exception.

#### Triggered parent and child orders

Some venues replace a tracked parent venue order with a child after a trigger. Treat both venue IDs
as one order context:

- Keep the client identity stable.
- Bind the child atomically with the trigger transition. The child ID becomes authoritative for
  later events and commands.
- If the child arrives during the binding race, use venue linkage to complete the tracked transition
  or defer the update. Do not route it as external.
- Once the child is authoritative, suppress stale parent acceptance and any superseded parent update
  that would regress child authority.

#### Incomplete and late updates

Keep these cases distinct from normal tracked events:

- An aggregate parent status without the trade identity or other fields required for a typed event
  remains a tracked no-op or deferred update. The authoritative child produces the live event, while
  report-based recovery remains in the reconciliation path.
- A fill with a new trade identity that arrives after the tracked lifecycle reached a terminal state
  remains a `FillReport`. The active order context is no longer available for a typed event, so
  reconciliation applies the late venue evidence. In this recovered state, use retained terminal
  identity only to correlate the report, never to construct a typed event or reactivate the order context.
- A venue `filled` status that arrives before its first definitive trade has not completed the tracked
  lifecycle. Keep normal tracked routing until a trade marked with the venue's terminal `filled` state
  has been routed. After every trade in that delivery is routed, route later new trade identities
  through report recovery.

Suppress terminal status replays and fills whose trade identity was already processed.

### Event ordering and deduplication

A venue can report the same transition through an order response, private stream, query, and
reconciliation result. Deduplicate by stable venue identity, not by the transport that delivered
the update:

- Use the venue trade or match ID for fills. Include account, instrument, or product identity when
  the venue does not guarantee global uniqueness.
- Share fill identity across live dispatch and reconciliation when those paths can overlap.
- Do not consume a deduplication key before parsing and routing succeeds. If the implementation
  reserves first, release the key after a failure so a replay can recover the event.
- Bound long-lived deduplication state, but retain enough history across reconnects to cover venue
  replay. Reset it only when the protocol proves old identifiers cannot return.
- Reuse the shared [`FifoCache` and `FifoCacheMap`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/cache/fifo.rs) when
  first-in, first-out eviction matches the replay contract. Keep adapter-specific locking where
  several state changes must remain atomic.
- Make repeated acknowledgements and order snapshots idempotent. They must not regress state or
  emit a second lifecycle event.

One state object can own active order context, pending correlation, replay deduplication, and terminal
tombstones. Even then, keep them as separate lifecycle concepts. Bound replay and tombstone state without
letting eviction reclassify an update for an active order as external.

For a tracked order, a definitive fill can arrive before an acknowledgement or open-order update. Emit a
required preceding lifecycle event only when both conditions hold:

- The adapter has complete order identity.
- The venue evidence proves that state.

Record the synthesized transition so a later acknowledgement does not duplicate it. Untracked orders continue
through reports rather than synthesized strategy events.

When parent and child updates can arrive on different streams:

- Serialize the venue order ID binding with the lifecycle events that publish it.
- Emit any required `OrderAccepted`, `OrderUpdated`, and `OrderTriggered` events before routing a
  child fill or cancellation.
- Route commands from the same authoritative binding. Do not infer it from an engine cache that may
  still be processing those events.

When a venue implements modify as cancel-replace, update the venue order ID mapping before routing the
replacement leg. Distinguish a stale cancel for the old leg from cancellation of the active replacement, and
calculate replacement quantity from current cumulative fills. This behavior is venue-specific and needs
focused race tests. It does not imply a shared dispatch state layout.

Focused tests distinguish tracked and external updates, fills that precede acknowledgement,
duplicates from overlapping sources, submission or venue-binding races, and stale post-terminal
updates. Test active-context retention separately from bounded replay eviction.

### Order command outcome policy

Use [Execution policies](../concepts/execution/policies.md) as the cross-adapter contract for
command delivery, event application, persistence, and recovery.

Separate three evidence classes:

- **Definitive local failure**: local evidence proves that the command was never transmitted. Deterministic
  validation before a submit is one example. Emit `OrderDenied` before `OrderSubmitted`. During cancel or
  modify preparation, emit `OrderModifyDenied` or `OrderCancelDenied` with the command ID only when both
  conditions hold:

  - The failure is attributable to that command.
  - The failure proves that the command was not sent.

  Otherwise, log the failure without inventing a command outcome.
- **Definitive venue result**: a structured venue response or status explicitly accepts, updates,
  or rejects one command. Emit the matching domain event.
- **Unknown outcome**: the request may have reached the venue, but no definitive result is
  available. Keep the command in flight for stream updates, polling, queries, or reconciliation.

```mermaid
flowchart TD
    command[Submit order] --> valid{Deterministic local validation passes?}
    valid -->|No| denied[OrderDenied]
    valid -->|Yes| submitted[OrderSubmitted]
    submitted --> unsent{Local evidence proves no transmission?}
    unsent -->|Yes| rejected[Emit OrderRejected]
    unsent -->|No| evidence{Definitive venue evidence?}
    evidence -->|Accepted or updated| event[Apply the venue event]
    evidence -->|Explicit rejection| rejected
    evidence -->|No| unknown[Keep the outcome unknown]
    unknown --> recovery[Resolve from stream, query, polling, or reconciliation]
    recovery --> event
    recovery --> rejected
```

If a submit failure occurs after `OrderSubmitted`, emit `OrderRejected` when local evidence proves
that the command was never transmitted. Otherwise, leave the order in flight unless definitive
venue evidence resolves it.

Transport errors, timeouts, disconnects, task cancellation, retry exhaustion, HTTP 5xx responses,
rate limits, missing acknowledgements, and parse failures after transmission usually leave an
unknown outcome. Do not convert them into a venue rejection.

For batch commands, apply evidence per order. A whole-request failure does not prove that each child command
failed. Treat venue messages such as "not found" or "already closed" according to documented venue semantics.
They can describe a race with a fill or cancellation, rather than an unambiguous command rejection.

Keep this policy independent of the HTTP or WebSocket path used to send a command.

### Submission recovery policy

Keep venue-specific recovery in the adapter. **Require `RetainUnresolved`** when supporting
`ResolveLocally` safely for a venue would add complexity to shared execution logic.

Return `true` from `ExecutionClientFactory::requires_order_retention_on_command_timeout` to declare the
requirement. If any configured execution client requires retention, `LiveNode` rejects a node
configured with `ResolveLocally` before creating clients.

To retain only one client's unacknowledged orders, return `true` from
`ExecutionClient::retain_unresolved_submissions` instead. The node then retains that client's orders after
recovery exhaustion, even when it is configured with `ResolveLocally`. If an order has no known client ID, the
node matches it by account.

In the integration guide, explain why local closure is unsafe and how later venue evidence can resolve
the order. See [Lighter outcome recovery](../integrations/lighter.md#outcome-recovery).

During shutdown, the node records retained submissions that still lack a native outcome or venue
confirmation before disconnecting clients. When investigating a close, use the original client order ID
to distinguish rejection before transmission, missing or queued venue evidence, and failure to apply evidence
that was eligible when the node recorded the result. See
[Submission recovery at shutdown](../concepts/live.md#submission-recovery-at-shutdown) for the ordering rules.

### Naming the evidence classes

Use consistent names so command failure classifications can be compared across adapters and the
same wire condition is classified consistently. Classify every state-changing order command failure as one
[`CommandFailure`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/execution/failure.rs) variant:

| Evidence class             | `CommandFailure` variant | Definitive event from this evidence |
| -------------------------- | ------------------------ | ----------------------------------- |
| Definitive local failure   | `NotSent`                | Valid                               |
| Definitive venue rejection | `VenueRejected`          | Valid                               |
| Unknown outcome            | `Ambiguous`              | Never                               |

An `Ambiguous` classification never emits a definitive event by itself. Later definitive evidence
from a stream update, query, poll, or reconciliation still resolves the command either way.

A definitive venue acceptance or update is not a failure and carries no variant. Apply the venue
event directly.

Use the evidence that lower layers preserve to classify one time at the execution boundary. Do not re-branch
on the error enum at each emit site. Apply this to each state-changing order command, submit, modify, and
cancel alike, including their batch and list forms. A classifier scoped to one command type leaves the others
to drift. Queries produce no terminal command event and need no classification.

Keep this axis separate from `is_retryable`. Retryability answers whether to send the request again. Ambiguity
answers whether the venue may already have acted on the first attempt. An error can be both, either, or
neither, and collapsing them is what makes an unknown outcome look like a rejection.

Three conditions are easy to misfile:

- An HTTP 5xx without definitive command evidence is ambiguous. It proves only that the command was not
  confirmed. It does not prove that the venue did not apply the command. A gateway 5xx does not prove that the
  request failed to reach the venue.
- A response parse failure is ambiguous, while a request encoding failure is `NotSent`. Both may
  surface as one serialization error variant, so classify by which side of the write boundary
  the failure occurred on.
- An HTTP 429 is ambiguous unless venue-specific evidence proves that the venue did not apply the command. A
  retry hint states when to send again. It does not prove that a repeat is safe.

### Separate diagnostics from strategy-facing reasons

Preserve a structured diagnostic error through classification and logging. Derive a
strategy-facing reason only at the execution event boundary, after the outcome and retry decisions.

For opaque errors from client traits, log only the operation and trusted public command metadata.
Keep typed status, venue code, or transport category at the adapter boundary where their types are known.
Do not format arbitrary error payloads to recover those details. Shared command loggers retain their error
parameter for caller compatibility and omit its text.

| Representation         | Consumers                                          | Required content                                                                                         |
| ---------------------- | -------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| Diagnostic error       | Classification, retry control, logs, and operators | Typed source plus available status, venue code, endpoint, backoff, transport, and decode context.        |
| Strategy-facing reason | Rejection events consumed by strategies            | Bounded venue meaning without HTTP prefixes, response envelopes, markup, control characters, or secrets. |

Format standardized local denial messages from
[`OrderDeniedReason`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/model/src/events/order/denied_reason.rs) with the minimum suffix
needed to identify the diagnostic context:

- Emit `CODE` when the denial needs no diagnostic suffix.
- Use `CODE: value` for one typed value or a free-text diagnostic. The code already identifies a
  single value, so do not repeat its name.
- Use `CODE: key=value, key=value` only when multiple typed values need disambiguation.
- Use `CODE: value; free text` when one typed value precedes a free-text diagnostic.

Only the leading code is canonical. Do not parse the diagnostic suffix to recover classification,
retryability, or command outcome.

Apply these rules at the boundary:

- Classify from typed or structured evidence. Never recover status, retryability, or command
  outcome from formatted display text.
- Extracting a clean reason must not erase the diagnostic error or the evidence used to classify
  it.
- Prefer documented venue error fields and codes. Sanitize and bound raw fallback text before
  logging, interning, or emitting it, and use a stable fallback when no useful text remains.
- Use the same adapter-owned classification and reason functions for equivalent venue evidence from HTTP,
  WebSocket, polling, or reconciliation.

Set `OrderRejected.due_post_only` from a structured venue code or flag when the protocol provides
one. Otherwise, use one narrow adapter-owned, source-backed message classifier across every venue
path. Test exact positive cases and close non-matching messages. Do not introduce a cross-adapter
venue classifier.

## HTTP client patterns

### Client structure

A common design separates three responsibilities:

| Layer            | Accepts                                 | Produces                                      | Owns                                                                           |
| ---------------- | --------------------------------------- | --------------------------------------------- | ------------------------------------------------------------------------------ |
| Raw client       | Venue request and query types.          | Venue response models and transport errors.   | Transport, authentication, rate limits, and exact wire encoding.               |
| Domain client    | Nautilus identifiers and domain values. | Domain objects, reports, or acknowledgements. | Operation semantics, parsing context, caching, and domain mapping.             |
| Execution client | Nautilus execution commands.            | Lifecycle events and execution reports.       | Command lifecycle, failure evidence classification, and terminal event policy. |

The execution client is the shared command outcome boundary. Raw and domain clients preserve enough
adapter-specific evidence to distinguish a failure before transmission from one after the venue may have
received the request. They keep their natural venue and domain return types. Do not make them return
`CommandFailure` only to standardize command handling.

Share the `CommandFailure` evidence classes and terminal event policy across adapters. Keep venue
error codes, response statuses, protocol semantics, and their mapping to evidence classes inside
the adapter. Do not introduce a cross-adapter venue classifier or shared classification trait.

Use one HTTP client layer when the protocol is small and a raw/domain split would only add
forwarding methods. Split by product when endpoints, signatures, or response models change for
different product families. The execution boundary remains the same in either structure.

Name low-level methods after the venue operation when practical, such as `get_instruments` or
`place_order`. Name domain methods after Nautilus semantics, such as `request_instruments`,
`submit_order`, or `cancel_order`.

#### Request flow

Whether one client or two own these responsibilities, keep their boundaries explicit:

1. At a domain boundary, validate Nautilus inputs and build typed venue parameters.
1. At the transport boundary, select the HTTP method and path, then serialize the exact query or
   body.
1. Allocate any required request identity, timestamp, or nonce. Sign the exact wire representation
   when needed, then send it through the shared `nautilus_network::http::HttpClient` with the
   applicable rate-limit keys.
1. Decode the response envelope and preserve transport, HTTP status, venue, and parse failures.
1. At a domain boundary, convert successful payloads to domain types with explicit instrument,
   account, and time context.

Keep typed request construction separate from sending. This makes signatures and canonical query
encoding testable without a server. Put response conversion in pure parser functions when it does
not need live state.

Typed request and query builders preserve the difference between an omitted field, an explicit zero, and an
empty value. Keep required venue parameters required. Omit absent optional parameters from the wire
representation. Test the exact serialized query or body.

Pagination tests cover cursor direction, inclusive boundaries, duplicate boundary records, and a
repeated cursor or empty page so pagination cannot loop forever.

### Request signing and authentication

For each attempt, build the exact canonical bytes required by the venue, then sign that
representation once. Test:

- Field order and delimiters.
- Timestamp and receive-window units.
- Decimal and enum encoding.
- Body or query hashing.
- Environment and account identifiers.
- Known venue vectors when available.

Keep nonce or sequence ownership explicit. If commands can run concurrently, define how the adapter
serializes, allocates, or rejects conflicting nonces. Never retry a signed state-changing request
with a new identity unless venue semantics make that safe.

Treat request identity, timestamp, and nonce as separate protocol fields even when the venue packs
them into one signed payload. The component that allocates a nonce also owns its ordering rule.

For request preparation and recovery:

1. Build and sign from the same reserved value.
1. Handle pre-send failure, uncertain transmission, and venue nonce rejection according to documented
   venue consumption semantics.
1. On a sequence mismatch, resynchronize from an authoritative source before issuing further
   state-changing commands.

Test deterministic vectors, concurrent allocation, monotonicity or uniqueness, and recovery after a
rejected sequence.

### Error handling and retry logic

Map transport, HTTP status, venue error, parse, and validation failures without erasing their source. Retry
only when the failure is classified as transient and the operation is safe to repeat. Compose both decisions
at the client boundary. A predicate on the error alone is not a complete retry policy. This contract applies
to HTTP and WebSocket request paths.

#### Classify transient failures

Keep transient failure classification adapter-owned because venue status codes, error codes, and
rate-limit semantics differ. Give each adapter transport one production classifier entry point.
Define rules shared by HTTP and WebSocket once within the adapter, then call them from those entry
points. Remove superseded classifier paths. Do not introduce a cross-adapter venue classifier or
shared trait.

#### Gate retries by operation safety

At each call site, bypass retry for an unsafe operation or pass a `should_retry` predicate that
combines transient failure classification with operation safety. A `POST` can be safe to retry and
a `DELETE` can be unsafe. This implements the [safety test](../concepts/execution/policies.md#safety-test).

A repeat is safe only when all these conditions hold:

- It cannot apply a state change twice.
- It cannot change an order that the first attempt did not name.
- It cannot report an earlier success as a rejection.

Apply those conditions to each operation:

- A read or other idempotent operation may retry a classified transient failure. A read-only
  `POST` may retry. A method allowlist, for example `GET` and `DELETE`, does not prove safety.
- A session-token request can retry only under these conditions:

  - A repeat only mints an additional short-lived token.
  - It does not revoke an existing session.
  - It does not create a lasting credential.
- Send submit, submit order list, modify, cancel, batch cancel, and cancel-all commands one time only. Retry
  only if duplicate detection for a stable request identity or idempotent semantics for the same target holds
  throughout the retry window.

That window is not only the time the first order rests open:

- It includes the time after the targeted order fills or cancels.
- It runs until any venue deduplication clock expires. End the retry budget inside that clock.

Betfair keeps a 45-second order retry budget inside a 60-second `customerRef` window.

When that test does not hold, send the command once. Leave the unknown outcome for stream updates,
queries, polling, or reconciliation. See [Preserve identity and ambiguity](#preserve-identity-and-ambiguity).

#### Preserve identity and ambiguity

Allocate the semantic request identity outside the retry closure and keep it stable across
attempts. Regenerate authentication timestamps, signatures, or other transport fields only when
changing them does not alter the venue's request identity or duplicate detection.

Ambiguity is monotonic across attempts for one semantic command. Once any attempt may have reached the venue,
a later failure stays ambiguous. A later venue rejection resolves ambiguity only if documented semantics make
the response authoritative for the same request identity. Those semantics must also prove that no attempt was
applied.

An acceptance resolves ambiguity only when it correlates to the same semantic command. Before you construct a
domain identifier or bind it to a local order, validate the returned venue identifier. Check its syntax and
expected scope. A non-empty string alone is not proof. A malformed or mismatched identifier leaves the outcome
ambiguous unless separate authoritative evidence proves rejection.

A venue duplicate-identity response shows that the venue saw an earlier request with that wire identity. Do
not treat it as a rejection of the original command by default. Use it to resolve the current command only
when the adapter proves the same semantic identity. If the identity may collide or its scope is uncertain,
keep the outcome ambiguous and reconcile it against venue state.

#### Handle backoff and termination

Respect venue backoff and rate-limit signals, and stop retries on cancellation. Use the shared
[`RetryManager`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/retry.rs) when its cancellation and backoff model fits.

`RetryManager` passes a typed [`RetryError`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/retry.rs) to the caller's error
callback: `Canceled`, `OperationTimeout`, `ElapsedBudgetExceeded`, or `InvalidConfiguration`. Match a variant
when the adapter must distinguish its control reason. Never branch on display text. The error returned for
`OperationTimeout` is evaluated by `should_retry`, so map it to the adapter's transient timeout variant when
timeouts should retry. Other synthesized reasons terminate without reclassification.

`InvalidConfiguration` is created before the operation can run, so it is a definitive local
failure. Preserve that evidence instead of mapping it to a transport or ambiguous outcome.

`RetryManager` control errors do not record whether the operation ran. Track possible transmission at the
adapter boundary for state-changing commands, treating entry into the send operation as possible transmission
unless more precise evidence exists. Classify cancellation, per-attempt timeout, and retry exhaustion as
`CommandFailure::NotSent` only when local evidence proves that no attempt was transmitted. If no such proof
exists, classify them as `CommandFailure::Ambiguous`.

Map each elapsed-budget termination path by transmission evidence rather than the returned error shape.
If an error supplies a minimum delay and the effective retry delay cannot fit within the remaining budget,
`RetryManager` returns the original operation error. It does not synthesize a budget error in this case.

#### Test retry behavior

Focused tests distinguish:

- Transient failures from permanent failures.
- HTTP 429 responses with and without a venue backoff hint when the protocol exposes one.
- A read-only or idempotent operation that retries, including a non-`GET` request, and a submit,
  modify, cancel, batch cancel, or cancel-all that is sent once. The mock server receives exactly
  one request for those commands. A transient failure after possible transmission leaves the
  outcome ambiguous and does not emit a rejection.
- A final failure after a possibly transmitted earlier attempt, including a later venue rejection.
- A duplicate-identity response for the same semantic command and a wire-identity collision with a
  different command.
- Stable semantic request identity across attempts, including retries with refreshed authentication
  fields when the protocol permits them.
- Cancellation, per-attempt timeout, and every elapsed-budget termination path before and after
  possible transmission.

#### Retry gate conformance

This table covers HTTP retry gates only. It is not a complete census, and it does not assess
WebSocket or gRPC retry. New adapters must follow the safety test. Do not copy an unsafe gate.

The status column uses these definitions:

- **Conforms**: The adapter decides by operation and sends an order command once unless repetition
  is safe.
- **Over-restricts**: Order commands are sent once, but the gate is the HTTP method, so a safe `POST`
  is not retried.
- **Unsafe**: An order command or another state change can be applied twice.

| Adapter        | Retry gate                                      | Order commands                                                                                                   | Status         | Notes                                                                                                                          |
| -------------- | ----------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- | -------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| Architect AX   | Method allowlist: `GET`, `HEAD`, and `OPTIONS`. | Sent once.                                                                                                       | Over-restricts | `POST /authenticate` is not retried.                                                                                           |
| Binance        | Method allowlist: `GET`.                        | Sent once.                                                                                                       | Over-restricts |                                                                                                                                |
| Betfair        | An ambiguous order retry reuses `customerRef`.  | Retried inside a 45-second budget and a 60-second `customerRef` window.                                          | Conforms       |                                                                                                                                |
| Bybit          | Method allowlist: `GET` and `HEAD`.             | Sent once.                                                                                                       | Over-restricts | Withdraw `requestId` is not a retry key.                                                                                       |
| Coinbase       | Method allowlist: `GET` and `DELETE`.           | Sent once.                                                                                                       | Over-restricts | A read-only preview `POST` is not retried.                                                                                     |
| Deribit        | JSON-RPC method: order methods do not retry.    | Sent once.                                                                                                       | Conforms       |                                                                                                                                |
| Derive         | Reads retry. Writes are sent once.              | Sent once.                                                                                                       | Conforms       | Place, cancel, and replace use `send_private_write`. Cancel-all and cancel-by-label use `send_private_once`.                   |
| Hyperliquid    | `/info` retries. `/exchange` does not.          | Sent once.                                                                                                       | Conforms       |                                                                                                                                |
| Kalshi         | Only operations classified as reads retry.      | Sent once.                                                                                                       | Conforms       |                                                                                                                                |
| Kraken Futures | Most `GET` requests retry. `POST` does not.     | Sent once.                                                                                                       | Over-restricts | Fill and order-event history `GET` requests and the read-only `/orders/status` `POST` are sent once.                           |
| Kraken spot    | Reads retry. Writes are sent once.              | Sent once.                                                                                                       | Conforms       | Batch submit and cancel send one request directly. Other writes use `send_request_once`. Reads also retry a non-auth HTTP 4xx. |
| Lighter        | Order and referral writes are sent once.        | Sent once.                                                                                                       | Conforms       |                                                                                                                                |
| OKX            | Path exemptions. Other `POST` paths can retry.  | One adapter attempt per HTTP order command. The execution client sends regular order commands via its WebSocket. | Conforms       | Regular HTTP single, batch, and cancel-all use `cancel-batch-orders`.                                                          |

### Rate limiting

The shared [`HttpClient`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/http/client.rs) supports one or more rate
limiters. Scope limiter state to the venue quota, not to a convenient Rust object:

- Share a bucket across clients and operations that consume the same allowance.
- Separate buckets only when the venue publishes independent quotas.
- Acquire all required quota before sending a request.
- Keep pagination and retry loops inside the same policy.

Match the venue's actual meter: window shape, burst behavior, endpoint weights, and shared external
traffic. A token bucket at the headline rate can still exceed a strict rolling window after an idle
burst. Do not assume wire latency creates headroom.

When the venue separately caps concurrent unacknowledged commands, add a closed-loop in-flight gate
beside the send-rate limiter. Release its slot on every terminal acknowledgement, rejection, or
send failure, and reset the gate on reconnect. A rate limiter alone cannot observe acknowledgement
latency.

Do not copy one adapter's bucket names or quotas into another. Document user-visible limits and
configuration in the integration guide.

## WebSocket client patterns

WebSocket dispatch follows the shared ownership and routing contract while module layout and state
containers remain adapter-specific. Keep new code aligned with the shared network abstractions,
bounded cache primitives, and nearest protocol peers. Do not treat one adapter's dispatch modules
or a union of venue state as the target architecture.

### Client structure

A common pattern separates an outer client from a handler task:

- The outer client owns lifecycle, authentication coordination, subscription intent, and the
  stream exposed to data or execution clients.
- The handler owns the `WebSocketClient`, serializes commands, decodes frames, and emits typed
  messages.
- Channels transfer owned commands and messages across the boundary.

Some adapters use stream mode and perform reconnection in the adapter. Others use the network
client's handler mode and automatic reconnection. Both are legitimate. Split market data and
trading handlers only when endpoints, authentication, throughput, or protocol semantics justify
the extra lifecycle.

Choose client boundaries from protocol facts:

| Protocol shape                                      | Structure to consider                                      | Obligation                                                                  |
| --------------------------------------------------- | ---------------------------------------------------------- | --------------------------------------------------------------------------- |
| One endpoint and one multiplexed protocol           | One client and handler                                     | Route by typed channel identity without duplicating lifecycle state.        |
| One protocol across separate product endpoints      | One orchestrator with a client collection                  | Connect, close, and replay intent for every active product client.          |
| Separate public, private, or trading endpoints      | Separate transports with shared models where useful        | Authenticate and recover each endpoint according to its own contract.       |
| Different wire formats, signing, or reconnect rules | Separate protocol modules behind shared data or exec logic | Keep shared instrument and order identity above the protocol-specific code. |

This table is a decision aid, not a target dispatch architecture. Do not split a client only to match another
adapter's filenames. Do not combine endpoints if this hides independent authentication, quotas, or recovery.

```mermaid
flowchart LR
    subgraph client["Client (orchestrator)"]
        cmd_tx["cmd_tx<br/>├ Subscribe { args }<br/>├ PlaceOrder { params }<br/>└ MassCancel { id }"]
        out_rx["out_rx<br/><- {Venue}WsMessage<br/><- Authenticated<br/><- ChannelData"]
    end

    subgraph handler["Handler (I/O boundary)"]
        cmd_rx[cmd_rx]
        out_tx[out_tx]
        ws[WebSocket]
    end

    cmd_tx --> cmd_rx
    cmd_rx -->|"serialize"| ws
    ws -->|"parse -> transform"| out_tx
    out_tx --> out_rx
```

The diagram shows the common ownership boundary, not required type or field names.

#### Handler initialization handshake (`SetClient`)

Several adapters move a connected `WebSocketClient` into an already running handler through a
`SetClient` command. Others construct or publish the handler differently. Preserve this invariant
in either design:

> No public subscribe, order, or control command can overtake handler initialization.

Use this startup order for command-based clients:

1. Create the transport and command channels privately.
1. Queue `SetClient`, required cache initialization, and initial subscription replay.
1. Publish the initialized sender under the existing publication lock.
1. Publish the connection epoch, if present, and then the active connection state.

Synchronize cache writers with the startup snapshot and sender publication so an update either enters
the snapshot or reaches the new handler. If cache dispatch depends on active state, publish that state
before releasing the guard. Synchronous cache writers must preserve the same ordering.

Keep authentication that awaits handler responses after handler startup and outside these locks.

Clients that construct a handler with its transport, or publish an initialized connection pool slot,
must preserve the same invariant. Test a command issued at the connection boundary so a race cannot
silently drop it. Also test that the client remains inactive while sender publication is blocked.

### Authentication

Use [`AuthTracker`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/websocket/auth.rs) when authentication state must be
shared across the client, handler, and reconnect path. The adapter still owns protocol details:

- Begin one authentication attempt and correlate the response.
- Mark positive success or failure from a definitive venue frame.
- Invalidate authentication on reconnectable connection loss.
- Fail waiters on terminal shutdown.
- Gate private replay and commands until authentication succeeds.

Refreshable tokens, multiple account sessions, and mixed public/private endpoints need
adapter-specific state. Keep that state close to the credential and subscription paths and cover
rotation or expiry with focused tests.

### Subscription management

Use [`SubscriptionState`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/websocket/subscription.rs) when the venue has
acknowledged subscriptions or reconnect replay. It separates intent from confirmation and includes
reference counts for duplicate subscribers.

| State               | Meaning                                                                      |
| ------------------- | ---------------------------------------------------------------------------- |
| Pending subscribe   | The client intends to subscribe and awaits venue confirmation or first data. |
| Confirmed           | The venue acknowledged the subscription or sent authoritative data for it.   |
| Pending unsubscribe | The client intends to remove the subscription and awaits confirmation.       |

| Trigger                                                | Shared operation                         | Result                                                          |
| ------------------------------------------------------ | ---------------------------------------- | --------------------------------------------------------------- |
| First local subscriber                                 | `try_mark_subscribe` or `mark_subscribe` | Record pending subscribe intent and send when required.         |
| Subscribe acknowledgement or authoritative first frame | `confirm_subscribe`                      | Move pending intent to confirmed.                               |
| Subscribe failure                                      | `mark_failure`                           | Keep subscribe intent pending for recovery.                     |
| Last local subscriber                                  | `mark_unsubscribe`                       | Remove active intent and record pending unsubscribe.            |
| Unsubscribe acknowledgement                            | `confirm_unsubscribe`                    | Remove pending unsubscribe without erasing a later resubscribe. |

Confirm from an explicit venue acknowledgement when the protocol provides one. If acknowledgements
are absent or unreliable, authoritative first data can confirm the topic. Both paths can coexist
because confirmation is idempotent. Never confirm from local send success alone.

On a negative subscribe result, call `mark_failure` so reconnect retains the intent. Correlate
unsubscribe results separately so a late subscribe acknowledgement cannot revive removed intent
and a stale unsubscribe acknowledgement cannot erase a later resubscription.

Derive a stable topic key from the venue subscription arguments. If replay would need lossy parsing of that
key, keep the original arguments. On reconnect:

1. Invalidate connection and authentication state.
1. Re-establish the transport.
1. Authenticate when required.
1. Replay active and pending subscribe intent.
1. Confirm subscriptions from explicit acknowledgements or authoritative data.
1. Notify downstream consumers when they must reset protocol state.

Do not replay pending unsubscriptions. Handle late or stale acknowledgements without reviving removed
subscriptions. `SubscriptionState` provides these state transitions. The adapter provides the wire
correlation.

### Message routing

Keep the routing boundary auditable:

- Decode a raw frame once.
- Handle transport control, authentication, and subscription acknowledgements before domain data.
- Validate the channel and product identity before choosing a parser.
- Convert a venue payload to one typed adapter message or a bounded sequence of messages.
- Dispatch domain events outside mutable protocol state where practical.
- Preserve enough identity to correlate execution responses and deduplicate overlapping sources.

The handler owns transport control, authentication, subscription acknowledgements, frame decoding,
and protocol correlation. The consuming data or execution client owns domain routing and emission.
Parsing may remain in the handler when it depends on handler-owned protocol state, but tracked versus
external execution ownership remains a client decision.

When reporting malformed frames, log the parse error separately from a sanitized, bounded payload excerpt.
Never log a raw authentication frame or a frame whose schema can contain secret material. Log a peer close
code at the transport layer that receives it. Keep arbitrary server-controlled reasons out of diagnostics,
but preserve them for retry classification or delivery when required. The adapter should not duplicate the
shared transport log.

Dispatch module layout, intermediate enum names, context registries, venue bindings, and state containers stay
adapter-specific. Prefer the smallest design that makes protocol ownership and state transitions testable.
Extract another component only when multiple adapters share its semantics and atomicity.

### Reconnection and shutdown

Reconnection must restore protocol state, not only the socket:

- Recreate or replace command paths before reporting the client active.
- Reauthenticate private sessions.
- Restore subscription intent and required instrument context.
- Reset sequence, snapshot, or gap state when the venue requires a fresh bootstrap.
- Preserve in-flight execution state needed to correlate late responses or reconciliation.

Support both WebSocket control frames and venue text heartbeats when applicable. Let the shared client handle
protocol control frames. Handle application heartbeat messages in the venue handler.

#### Silent peers and stopped feeds

In handler mode, `WebSocketConfig` has two timeouts that trigger a reconnect:

| Setting                  | Detects                               | Refreshed by                                            | When unset                                                       |
| ------------------------ | ------------------------------------- | ------------------------------------------------------- | ---------------------------------------------------------------- |
| `heartbeat_timeout_secs` | A peer that sends nothing.            | Any inbound frame, including Ping and Pong.             | Three heartbeat intervals, or disabled when no heartbeat is set. |
| `idle_timeout_ms`        | A live connection that sends no data. | Text and Binary frames only, including text heartbeats. | Disabled.                                                        |

Prefer `heartbeat_timeout_secs`. Set `idle_timeout_ms` only when the venue guarantees periodic data. Otherwise,
a quiet market causes reconnects. Stream mode ignores both settings, so the stream owner must detect a dead
connection.

#### Reconnect ownership

A handler-mode client requests a reconnect through the shared client rather than a private reconnect loop. Its
`request_reconnect` returns `true` only when the call moves an active client into reconnecting. If the adapter
must distinguish `ReconnectRequestOutcome` variants, use the reconnect handle's `request_reconnect`.
Transports that are already reconnecting, disconnecting, closed, or unsupported each need a different
response. Stream-mode clients own their reconnect loop, and their handles report `Unsupported`.

:::note
Never require the old socket to remain live until a replacement is ready. Use the existing reconnect
path instead of adding parallel connection ownership and epoch coordination to avoid a
reconnect gap.

Execution reconciliation can often recover missed order and fill state. Use venue-supported snapshots
or replay for market-data gaps. Recovery depends on venue coverage and does not guarantee delivery of
every missed message.
:::

#### Outbound commands during reconnect

A handler may queue commands known not to have been written while the shared client reconnects. Resume
sending after required session state is restored, preserving command identity. Do not replay commands
whose write outcome is unknown. Queued commands can still reach the venue after local timeout resolution;
see [terminal reconciliation provenance](../concepts/execution/policies.md#terminal-reconciliation-provenance).

#### Shutdown

Shutdown signals tasks, asks the transport to close, and then joins or aborts owned work according
to a bounded policy. Make repeated shutdown safe. Do not assume a handler `JoinHandle` has one
owner when client objects can be cloned.

### Backpressure

Shared WebSocket transport and adapter event paths use **unbounded** Tokio channels so receive
loops do not wait for queue capacity. Preserve that convention for live event paths. Introducing a
bounded channel, coalescing, dropping, or disconnect-on-full policy changes platform semantics and
needs an explicit shared design, not an adapter-local change.

An unbounded queue trades backpressure for memory growth. Keep receive-loop work focused, expose
handler failure, and test recovery from a disconnected consumer. Never drop execution events.
Market data can use snapshot and resynchronization only when its protocol contract defines that
recovery.

## Task management

Classify every production task by its owner before choosing its storage and shutdown path.

| Ownership           | Use                                                                                         | Required behavior                                                                                  |
| ------------------- | ------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| Session-scoped      | Stream consumers, keepalives, health polls, refresh loops, and reconnect drivers.           | One session group owns the task from successful admission through disconnect or failed startup.    |
| Command-scoped      | Work spawned by synchronous data requests or execution commands.                            | A separate command group owns the task without tying its outcome to the transport session.         |
| Explicitly singular | One task whose handle or typed result must remain in owning state for direct joining.       | Store one named handle and apply the same bounded join, forced abort, and failure reporting rules. |
| Handler-local       | Retry futures, send workers, and child work created and joined inside one handler.          | The handler drains the work before it exits and exposes failure to its owner.                      |
| Protocol exception  | Typed fan-out results, keyed timeouts, or work whose local join preserves protocol meaning. | Keep the exception local, state why a shared group would lose meaning, and test its shutdown path. |

Use separate session and command groups even when both groups have the same timeout policy. A
disconnect ends the session, while an accepted command can still need reconciliation or an
explicit ambiguous outcome. Do not let transport shutdown silently reclassify that command result.

### Task storage and observation

[`TaskGroup`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/task.rs) supplies the shared live-client policy for unit-output
session and command tasks. Use `TaskGroup::spawn_named` when client state must observe a grouped
task's logical name, instance identity, or terminal state. Its `TaskRef` is read-only: the group
remains the sole owner of cancellation and joining. Read-only observation does not make the task
explicitly singular.

`TaskRef::is_active` and `TaskRef::is_finished` expose the same one-way lifecycle state. Active means the task
was admitted and has not reached a terminal state. A task may finish before `spawn_named` returns. Neither
state proves that the user future received its first poll.

For an explicitly singular task, store the handle in a `TaskSlot`, or in a `SharedTaskSlot` when cloned clients
share the task. Drain a `TaskSlot` with `finish_task` and a `SharedTaskSlot` with `SharedTaskSlot::finish`. Both
apply the bounded policy without erasing a typed result. Use `TaskGroupGuard` to close task groups and roll back
when startup fails.

For another explicit ownership pattern, spawn through `nautilus_common::live::get_runtime().spawn()` as
described in [Async code](rust.md#async-code), then retain or locally await the returned handle.

### Spawn through a task group

Synchronous client trait methods must not block an active Tokio runtime. Clone owned inputs, spawn
the asynchronous operation, and return the local validation result. Register client-owned work
through its `TaskGroup`. The group stores the handle before opening the task's start gate, so a
concurrent shutdown either owns the task or rejects its admission.

The [Tokio usage hook](https://github.com/nautechsystems/nautilus_trader/blob/develop/.pre-commit-hooks/check_tokio_usage.sh) rejects `tokio::spawn` in
adapter production code and requires fully qualified Tokio spawn, time, and sync paths.

Keep the synchronous boundary small. This example suits commands whose failure needs only a log. A data request
must also [complete on failure](#request-completion):

```rust
fn spawn_command<F>(&self, description: &'static str, future: F)
where
    F: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let future = async move {
        if let Err(e) = future.await {
            log::warn!("{description} failed: {e:?}");
        }
    };

    if let Err(e) = self.command_tasks.spawn(future) {
        log::warn!("Skipping {description} after shutdown began: {e}");
    }
}
```

Validate the command and clone each input before constructing the future. Work that outlives the trait call
must not capture these values:

- A `RefCell` borrow.
- A cache guard.
- A clock borrow.
- A reference to the command.

When a long-lived task creates children, capture a `TaskSpawner` from the owning group. Use
`TaskSpawner::spawn_named` when those child tasks also need identity in shutdown failures. A spawner from an
older generation cannot register work in the replacement generation.

Give each task:

- One owner responsible for joining or aborting it.
- A stable description for failure logs.
- A cancellation path.
- Owned inputs that do not retain `RefCell` or engine borrows.

Keep typed task results local to the component that awaits them. Do not erase a `JoinHandle<T>` to
fit a unit-output group when `T` carries order, transport, or startup evidence.

### Shut down and reopen task generations

Task shutdown has separate synchronous and asynchronous phases:

1. `stop`, `reset`, and `dispose` call `begin_shutdown`. This closes admission and cancels the
   current generation without blocking the runtime.
   Use `abort` instead only when the existing synchronous contract requires immediate task
   cancellation.
1. `disconnect`, or the next asynchronous `connect`, closes the generation's transports in their
   required protocol order and calls `finish_shutdown` with bounded graceful and forced intervals.
1. `finish_shutdown` repeatedly drains tasks registered by an allowed race. It reports unexpected
   cancellations and join failures. After the graceful interval, it aborts unfinished work. It awaits the
   forced abort within its second bound.
1. `start_generation` reopens the group only after the prior generation drains. A timeout retains
   the remaining handles and keeps admission closed.

When `connect` fails after creating a transport or admitting a task, apply the same sequence before returning
the startup error. Close all transports created by that attempt. Drain both session and command work that
cannot survive the failure. Include teardown failures in the returned or logged evidence.

Make repeated `begin_shutdown` and `finish_shutdown` calls safe. A synchronous lifecycle method may
begin teardown more than once before an asynchronous boundary finishes it.

### Never use `block_on` in trait methods

Live runners call synchronous data and execution methods from within Tokio. Calling `block_on`
there can panic because a runtime is already active.

| Boundary                                       | Adapter action                                            | Reason                                                                |
| ---------------------------------------------- | --------------------------------------------------------- | --------------------------------------------------------------------- |
| Synchronous `DataClient` or `ExecutionClient`  | Clone owned inputs, spawn the operation, and return.      | The live runner may already be executing the method inside Tokio.     |
| Async client, handler, or task method          | Await the operation or select it with cancellation.       | The async boundary already participates in the active runtime.        |
| Top-level binary or dedicated non-Tokio thread | Block only when that boundary owns the runtime lifecycle. | No ambient runtime exists when the boundary is constructed correctly. |
| Test                                           | Use `#[tokio::test]` or a test-owned runtime.             | The harness owns runtime setup and avoids nested `block_on` calls.    |

Do not use the top-level and test exceptions to justify blocking inside a live client trait
method. Redesign an ambiguous boundary as async.

### Graceful shutdown with `CancellationToken`

Use `CancellationToken` when several tasks share a lifecycle. Select cancellation alongside
streams, timers, or response channels. For grouped tasks, obtain child tokens from the generation
group or spawner and let `begin_shutdown` cancel their parent. Obtain the replacement token only
after `finish_shutdown` drains every handle and `start_generation` reopens the group. Reusing a
canceled token makes replacement tasks exit immediately, while replacing it before the drain lets
old work cross the reconnect boundary.

## Testing

Tests prove adapter semantics at progressively wider boundaries. Store canonical valid fixtures under
`test_data/` and keep network access out of ordinary unit and integration tests. Source valid payloads from
official venue documentation or captured venue responses. Do not hand-fabricate them. Synthetic malformed or
mutated inputs stay useful for negative, property, and fuzz tests when the test marks them as such.

| Boundary                    | Typical location                                                  | Required proof                                                                                  |
| --------------------------- | ----------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| Pure protocol logic         | `src/**` test modules                                             | Symbols, enums, timestamps, decimals, signatures, codecs, parsers, and malformed input.         |
| Public Rust client boundary | `tests/`                                                          | Typed HTTP and WebSocket behavior through mock servers, event dispatch, lifecycle, and retries. |
| Rust PyO3 boundary          | `tests/integration/python.rs` or another feature-gated crate test | Module registration, conversion, constructors, and representative async calls.                  |
| Public Python package       | `python/tests/unit/adapters/`                                     | Package imports, config, factories, and user-visible behavior not proved by Rust tests.         |
| Live venue acceptance       | Adapter examples or test nodes                                    | Authentication, subscriptions, execution, reports, recovery, and advertised limitations.        |

### Rust testing

Shared repository test policy uses `#[rstest]` for Rust test functions, permits
`#[tokio::test]` for async tests, and rejects arrange/act/assert comments. The
[testing conventions hook](https://github.com/nautechsystems/nautilus_trader/blob/develop/.pre-commit-hooks/check_testing_conventions.sh) enforces these
repository-wide rules.

Exercise adapter behavior through the same entry points production uses. Keep fixtures and private
state probes in test-only modules. Use a child test module when a test needs private access, and keep
production visibility as narrow as its callers require.

#### Fixtures and parser assertions

Use exact fixture values and assert every stable output field. Distinct inputs should expose field
swaps, omitted values, wrong precision, and accidental defaults.

Parser and serializer tests should cover:

- One realistic fixture for every supported message or instrument family.
- Boundary values for decimal precision, quantities, timestamps, IDs, and enum codes.
- Unknown, missing, null, and malformed fields according to the venue contract.
- Round trips or canonical bytes where the protocol defines them.
- Stable errors for rejected input.

Keep the complete venue envelope when status fields, pagination cursors, timestamps, or nested result wrappers
affect behavior. Record fixture provenance in the fixture, a nearby README, or a source manifest. Use separate
real payloads for structurally distinct states, such as long, short, flat, empty, and partially filled. Do not
mutate one happy-path fixture into all valid cases.

If HTTP and WebSocket tests share fixture loaders or model builders, place test-only code in a
`common::testing` module. Do not copy that shared test code into production modules. This pattern is optional
when no test code is shared.

#### Client synchronization

Drive public client methods through mock HTTP or WebSocket servers. Assert emitted events,
requests, connection state, subscription state, retry count, and shutdown behavior.

For clients with background sessions, test that startup rolls back if the session stops before
`connect()` returns. Test repeated `connect()` while the session is recovering and verify that
a later retry can become ready.

Prefer a notification owned by the test or mock when the operation exposes one. Subscribe before
reading authoritative state, then recheck it after every notification so a transition between the
read and the await cannot be missed. When no suitable signal exists, use
[`wait_until_async`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/testing.rs). A short sleep is valid when the time window
itself is under test, but it should not mask a missing synchronization point.

When a test pauses the Tokio clock around real loopback I/O, wrap the I/O in
`nautilus_testkit::clock::with_clock_hold`. Otherwise, Tokio can advance the paused clock and expire a timeout
while the I/O is pending. Wait for an observable event, then advance the clock explicitly.

### Functional and integration testing

Exercise each public boundary with both successful and adverse protocol evidence:

| Surface          | Successful evidence                                                                       | Failure and recovery evidence                                                                           |
| ---------------- | ----------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- |
| HTTP client      | Exact method, path, query or body, authentication, and typed response.                    | Missing credentials, venue errors, malformed bodies, retry classification, and pagination termination.  |
| WebSocket client | Connection, authentication, heartbeat, subscription acknowledgement, and typed routing.   | Authentication failure, malformed frames, stale acknowledgements, disconnect, replay, and shutdown.     |
| Data client      | Requests and subscriptions produce complete domain events with correct identity and time. | Freshness, filtering, malformed input, stream gaps, unsubscribe, and reconnect behavior.                |
| Execution client | Commands produce ordered events, account state, and reconciliation reports.               | Local denial, definitive rejection, unknown outcome, duplicates, partial batches, and startup recovery. |

Mock transports should expose enough state to assert requests, connection count, authentication,
subscriptions, and emitted events. Wait for those observable conditions instead of sleeping.
Assert both sides of the boundary: the exact venue request and the resulting Nautilus event or
report.

Data tests cover each advertised request and subscription, plus:

- Instrument identity, precision, and freshness.
- Exactly one completion with the original request ID after success, an empty result, failure, and shutdown.
  Test a provider error separately from a successful empty result. If a later page fails, check that
  `DataEvent::RequestFailed` includes any usable rows and the adapter does not certify source coverage.
- Snapshot and incremental order-book boundaries. If the venue supplies a snapshot sequence number
  or generation time, check each available field against the venue payload, even for an empty snapshot.
- Multiple symbols or product families sharing a connection.
- Acknowledgement, rejection, unsubscribe, reconnect, and resubscribe behavior.
- Malformed or unknown messages without loss of subsequent valid data.

Execution tests cover each advertised command and report, plus:

- Local denial before submission.
- Definitive venue rejection.
- Diagnostic context and the exact clean strategy-facing reason for each changed rejection path.
- Unknown transport outcomes that remain reconcilable.
- An ambiguous attempt followed by a definitive-looking response.
- Missing, malformed, and mismatched returned venue identifiers.
- Structured error fields and bounded raw-body fallbacks: empty, plain text, malformed structured
  data, markup, invalid UTF-8, and oversized input.
- Equivalent HTTP, WebSocket, polling, and reconciliation evidence producing the same reason and
  classification.
- Structured post-only evidence or an exact text classifier, including close non-matching messages.
- Partial and per-order batch results.
- Duplicate or out-of-order stream updates.
- Account state, open orders, fills, positions, and startup reconciliation.
- One fixed cutoff across bounded order and fill queries, including records on the boundary.
- Complete and incomplete mass statuses for each independently failing report source.
- Position snapshot coverage after reconnect, skipped rows, explicit flats, and absent instruments.
- Exact order recovery without position or portfolio effects when bounded history is incomplete.
- Idempotent stop, reset, and disposal.

Keep adapter tests focused on adapter behavior. The
[data testing specification](spec_data_testing.md) and
[execution testing specification](spec_exec_testing.md) define the shared scenario catalogs and
skip rules. Link to them instead of copying partial lists into an adapter README.

#### Historical request boundaries

Use a fixed set of venue rows to check the outgoing queries, the adapter's response, and the rows the
actor receives. When the rows implement `HasTsInit`, the data engine trims the batch to the inclusive
bounds on `ts_init` before delivery. This can hide a filtering error in the adapter.

Exercise each supported combination of `start`, `end`, and `limit`, including requests with no time bounds.

- Test limits at and just above the page size. For example, if the venue returns 100 trades per page
  and the adapter supports pagination, provide at least 101 trades and request 100, then 101.
  Check the second page's cursor and the ordered trade IDs. Include distinct trades with the same
  timestamp across the page boundary.
- Place bounds at a row's `ts_init` and just to either side. If the venue accepts only millisecond
  timestamps, start one microsecond after a trade's `ts_init` and check that the adapter excludes it.
- If recent and historical endpoints overlap, test windows on either side of the cutoff and across it.
  Include an empty recent page for which the history endpoint still has rows. Check for missing or
  duplicate rows where the adapter switches endpoints.

Check [request completion](#request-completion) separately from source coverage. For example, if a
single response reaches the limit before the adapter verifies the whole range, expect a plain
`DataEvent::Response`. The actor still receives a completed envelope.

### Acceptance testing

Run acceptance tests only after deterministic tests pass. Use testnet or a controlled account and
record:

- Venue environment and product.
- Supported and skipped specification cases.
- Order types and flags exercised.
- Reconnect or recovery cases exercised.
- Venue restrictions, rate limits, and known gaps.

Acceptance tests must verify events and venue state, not only the absence of errors. Clean up open
orders and positions according to the test plan, and never infer production support from one happy
path.

For historical requests, [compare the full result with venue data](spec_data_testing.md#historical-request-validation).

Provide the applicable tester entry points:

- Rust: `crates/adapters/<adapter>/examples/node_data_tester.rs` and
  `node_exec_tester.rs`, with product subdirectories when protocols split by product.
- Python: `examples/live/<adapter>/data_tester.py` and `exec_tester.py`, using `LiveNode` and
  the Rust config and factory classes.

Python tester settings live in module-level constants at the top of the file. Running the script
connects and starts immediately without CLI flags.

**Execution testers place real orders by default.** State this in a warning at the top of the module. Set
`dry_run=False` explicitly in `ExecTesterConfig` to advertise the dry-run option. Rust tester controls vary.
Inspect them before running.

### Python boundary testing

For Python-exposed adapters, test the Rust module before testing broad Python workflows. Verify:

- The module imports at the runtime path.
- Stub metadata points to the public adapter package.
- Config conversion preserves optional values and rejects unknown fields.
- Factories downcast config and construct the correct Rust client.
- Representative async client methods convert success and error results.

Use `instrument_any_to_pyobject` and `pyobject_to_instrument_any` at Python instrument boundaries
to preserve the concrete instrument variant in both directions.

Regenerate stubs with `make py-stubs` after changing exported Rust types or signatures. The
[generated drift check](https://github.com/nautechsystems/nautilus_trader/blob/develop/scripts/ci/check-generated-drift.bash) verifies that generator
inputs and committed `.pyi` output agree.

## Performance and robustness

Add these suites late, after functional, integration, and acceptance work establishes correct behavior. They
deepen assurance for confirmed hot paths and untrusted venue input. They do not replace conformance tests.

### Canonical benchmarks

Use Criterion for a deep performance pass on production boundaries that measurements identify as
important. The Lighter and Derive suites provide the reference structure:

| Suite               | Canonical boundary                                                                                                   | Reference                                                                                                                                                                                                                                              |
| ------------------- | -------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `benches/data.rs`   | Raw venue frame or payload through decoding, parsing, cache lookup where required, and Nautilus domain construction. | [Lighter data](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/lighter/benches/data.rs), [Derive data](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/derive/benches/data.rs)           |
| `benches/exec.rs`   | Order command through serialization and signing. Where applicable, inbound execution payload through event dispatch. | [Lighter execution](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/lighter/benches/exec.rs), [Derive execution](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/derive/benches/exec.rs) |
| `benches/micros.rs` | Decode-only, parse-only, and focused component costs that localize a regression found at a pipeline boundary.        | [Lighter micros](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/lighter/benches/micros.rs), [Derive micros](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/derive/benches/micros.rs)   |

Put shared realistic instruments, payloads, signer state, and other fixtures in
`benches/common/`. Construct stable setup, allocation, and state outside the timed region when
production does not pay that cost per operation. Include setup when it is part of the real hot
path.

Measure representative end-to-end pipelines first. Add diagnostic components to explain a
regression, not to inflate the suite. Set throughput when bytes, messages, orders, or another unit
clarifies operational capacity.

Add venue-specific suites for confirmed hot paths such as signing, hashing, binary codecs, or
authentication. Lighter has focused cryptographic suites, and Derive has a signing suite. Do not
require a category that the adapter does not use. Recorded Lighter signing numbers and the official
Go comparison live in the
[Lighter adapter benchmarks](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/lighter/benches/BENCHMARKS.md).

Follow the repository [benchmarking guide](https://github.com/nautechsystems/nautilus_trader/blob/develop/BENCHMARKING.md) for tool choice, baselines, noise
control, and result reporting. Use the
[Criterion practitioner guide](benchmarking.md#writing-criterion-benchmarks) for benchmark
structure and local commands.

### Fuzz testing

Coverage-guided fuzzing adds assurance where arbitrary venue bytes or values cross a trust
boundary. Prioritize:

- Raw WebSocket or binary frame decoding.
- Decimal, timestamp, symbol, and enum normalization.
- Signing payload and canonical encoding.
- Hashes and binary codecs.
- Nonce or sequence allocation.
- Other venue-specific parsers and encoders that accept untrusted input.

Seed parser and decoder corpora with representative payloads from `test_data/` when they improve
coverage. Keep harnesses below live network and runtime layers unless the target specifically
needs one of those boundaries.

Panic freedom is only the baseline. Assert deterministic properties such as:

- Encode/decode round trips.
- Canonical encoding and idempotence.
- Length, precision, range, and allocation bounds.
- Deterministic hashes and signatures.
- Monotonic nonce or sequence models.
- Agreement with an independent implementation.
- Stable rejection for invalid input.

Use differential fuzzing when a sufficiently independent reference exists. Lighter's scalar
multiplication target and Derive's nonce model show how to compare implementations without putting
network state in the harness.

Canonical adapter wiring is:

| Surface                                                                                                             | Required wiring                                                                    | Enforcement or use                                                            |
| ------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| Adapter `[features]`                                                                                                | `fuzz = ["nautilus-live/fuzz"]`                                                    | Enables the shared fuzz support without changing normal builds.               |
| Adapter `[package.metadata]`                                                                                        | `cargo-fuzz = true`                                                                | Lets `cargo fuzz` treat the adapter manifest as a fuzz package.               |
| Adapter `[[bin]]`                                                                                                   | One entry per target with the `fuzz` feature and `test`, `doc`, and `bench` false. | Registers discoverable binaries without adding them to ordinary test runs.    |
| `fuzz/fuzz_targets/`                                                                                                | Focused targets below live network and runtime layers.                             | Keeps arbitrary input at the parser, codec, normalization, or model boundary. |
| [`scripts/fuzz-adapter.sh`](https://github.com/nautechsystems/nautilus_trader/blob/develop/scripts/fuzz-adapter.sh) | Adapter target discovery and repeated time-sliced runs.                            | Uses the registered binaries and preserves corpus and artifact locations.     |

Adapter crates must not depend directly on `libfuzzer-sys`. The
[Cargo conventions hook](https://github.com/nautechsystems/nautilus_trader/blob/develop/.pre-commit-hooks/check_cargo_conventions.sh) enforces the shared
feature path. Use the focused [Lighter fuzz README][lighter-fuzz] and
[Derive fuzz README][derive-fuzz] for setup, corpus, artifact, and target commands instead of
copying every invocation here.

## Documentation

Create or update `docs/integrations/<adapter>.md` with:

- Supported products, environments, data types, order types, and reports.
- Authentication and environment variables.
- Config examples and factory registration.
- Venue limits, reconciliation behavior, and known gaps.
- Testnet or sandbox differences.
- Links to venue protocol documentation used by the implementation.

Keep capability claims testable and name legitimate exceptions. Link to shared
[configuration](../concepts/configuration.md), [benchmarking](https://github.com/nautechsystems/nautilus_trader/blob/develop/BENCHMARKING.md), and testing
guides instead of copying their policy.

Follow the repository [documentation guide](docs.md) and
[Markdown style guide](markdown_style.md). Change generator inputs and regenerate generated output.

## Testing spec references

Use these shared specifications to plan and report adapter conformance:

- [Data client testing specification](spec_data_testing.md).
- [Execution client testing specification](spec_exec_testing.md).

[binance]: https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/binance/src/lib.rs
[bybit]: https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/bybit/src/lib.rs
[derive]: https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/derive/src/lib.rs
[derive-fuzz]: https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/derive/fuzz/README.md
[kraken]: https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/kraken/src/lib.rs
[lighter]: https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/lighter/src/lib.rs
[lighter-fuzz]: https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/lighter/fuzz/README.md
[okx]: https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/okx/src/lib.rs
