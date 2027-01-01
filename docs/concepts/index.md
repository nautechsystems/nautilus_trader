# Concepts

These guides explain the core components, architecture, and design of NautilusTrader.

## [Overview](overview.md)

Main features and intended use cases for the platform.

## [Glossary](glossary.md)

The glossary defines terms used across the platform and links to their concept guides.

## [Architecture](architecture.md)

System components, runtime boundaries, and data flows.

## [Actors](actors.md)

The `DataActor` is the base component for interacting with the trading system.
Covers capabilities and implementation details.

## [Strategies](strategies.md)

How to implement trading strategies using the `Strategy` component.

## [Instruments](instruments/)

Instrument definitions for tradable assets and contracts.

## [Synthetics](synthetics.md)

User-defined instruments whose prices are computed by evaluating a numeric expression over component instrument prices.

## [Continuous Futures](continuous_futures.md)

Consecutive futures contracts form one adjusted bar series through an explicit roll table. The guide covers
the four adjustment modes, request and subscription flow, and the mid-bar roll boundary policy.

## [Value Types](value_types.md)

The immutable numeric types (`Price`, `Quantity`, `Money`) used throughout the platform,
including their arithmetic behavior, precision handling, and type-specific constraints.

## [Data](data/)

Built-in data types for the trading domain, and how to work with custom data.

## [Events](events/)

Order, position, account, time, and system events. The guide covers handler dispatch, how fills
produce position events, and how to trace orders to positions.

## [Callback Queueing](callback_queueing.md)

When actor and strategy handlers run during a backtest or live run, what state they read, and how a
delivery failure ends a run.

## [Event Sourcing](event_sourcing.md)

The durable event-store log for state-affecting messages, including capture boundaries,
correlation headers, replay modes, recovery anchors, and verifier behavior.

## [Options](options.md)

Option instrument types, venue-provided Greeks streaming, option chain subscriptions
with strike range filtering, and snapshot aggregation.

## [Greeks](greeks.md)

Option Greeks (delta, gamma, vega, theta) from two paths: venue-provided real-time Greeks through the
Rust/PyO3 `OptionGreeks` type and local Black-Scholes computation through `GreeksCalculator`. Local
computation supports shock scenarios, beta weighting, and portfolio aggregation.

## [Custom Data](custom_data.md)

How the custom data system works across Python and Rust: registration, persistence,
Arrow encoding, and runtime routing through actors and strategies.

## [Order Book](order_book.md)

The high-performance order book, own order tracking, filtered views for net liquidity, and binary market support.

## [Execution](execution/)

Trade execution and order management across multiple strategies and venues simultaneously (per
instance), including component and message flow, venue-boundary policies, execution algorithms,
and reconciliation.

## [Orders](orders/)

Available order types, supported execution instructions, advanced order types, and emulated orders.

## [Positions](positions.md)

Position lifecycle, aggregation from order fills, PnL calculations, and position snapshotting
for netting OMS configurations.

## [Cache](cache.md)

The `Cache` is the central in-memory store for all trading-related data.
Covers capabilities and best practices.

## [Message Bus](message_bus.md)

The `MessageBus` enables decoupled messaging between components, supporting point-to-point,
publish/subscribe, and request/response patterns.

## [Accounting](accounting.md)

Account types (cash, margin, betting, and wallet), the `AccountBalance` and `MarginBalance` data model, and
per-instrument versus account-wide margin scopes. The guide also covers the strategy query API, built-in
margin models, and the adapter convention across live venues.

## [Portfolio](portfolio.md)

The `Portfolio` tracks all positions across strategies and instruments, providing a unified view
of holdings, risk exposure, and performance.

## [Reports](reports.md)

Execution reports, portfolio analysis, PnL accounting, and backtest post-run analysis.

## [Logging](logging.md)

High-performance logging for both backtesting and live trading, implemented in Rust.

## [Backtesting](backtesting/)

Backtest APIs, data and venue setup, execution sequencing, fill simulation,
accounts, funding, and margin configuration.

## [Behavioral Models](behavioral_models.md)

How the runtime uses Rust and Python implementations of fill, fee, margin, and latency models.

## [Visualization](visualization.md)

Interactive tearsheets for analyzing backtest results, including charts, themes, customization options, and
custom visualizations through the extensible chart registry.

## [Configuration](configuration.md)

How config structs work across Python and Rust: default resolution, the `T` vs `Option<T>`
convention, builder patterns, and common fields shared across adapters and engines.

## [Live Trading](live.md)

Running the same strategy and execution-algorithm code in live markets while accounting for venue,
transport, timing, persistence, external-activity, and reconciliation behavior.

## [Adapters](adapters.md)

Requirements and best practices for developing integration adapters for data providers and trading venues.

## [Networking](networking.md)

Architecture, reliability policy, and performance characteristics for the shared HTTP, WebSocket,
and raw TCP socket clients.

## [Rust](rust.md)

Writing actors, strategies, and running backtests and live trading in pure Rust
using the `crates/` implementation directly.

## [Python](python.md)

Python application composition and user components running on the Rust core through PyO3,
including ownership, async execution, and public API boundaries.

## [DST](dst.md)

Deterministic simulation testing (DST): the contract for seed-replayable execution and the source-level seams
that implement it. The guide also covers the pre-commit hook that enforces the contract and the known scope
boundaries.

:::note
If these guides and the API reference disagree, the API reference is correct.
:::
