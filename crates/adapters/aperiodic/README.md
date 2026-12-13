# nautilus-aperiodic

[![build](https://github.com/nautechsystems/nautilus_trader/actions/workflows/build.yml/badge.svg?branch=develop)](https://github.com/nautechsystems/nautilus_trader/actions/workflows/build.yml)
![license](https://img.shields.io/github/license/nautechsystems/nautilus_trader?color=blue)
[![Discord](https://img.shields.io/badge/Discord-%235865F2.svg?logo=discord&logoColor=white)](https://discord.gg/NautilusTrader)

[NautilusTrader](https://nautilustrader.io) adapter for the
[Aperiodic market data API](https://aperiodic.io/api-docs?ref=nautilus).

The adapter provides authenticated REST and WebSocket access to perpetual market aggregates for
Binance USD-M, OKX, and Hyperliquid. It includes a live data client and a standalone loader, with
optional Python bindings.

## NautilusTrader

[NautilusTrader](https://nautilustrader.io) is an open-source, production-grade, Rust-native trading engine
with a deterministic, event-driven architecture for multi-asset, multi-venue systems.

The system spans research, simulation, and live execution, providing research-to-live semantic parity.

## Capabilities and limits

| Capability      | Support                                                             |
| --------------- | ------------------------------------------------------------------- |
| Discovery       | Dataset catalog, Atlas symbols, and listing descriptions.           |
| Historical data | Typed Parquet on either REST clock, up to 31 days per request.      |
| Live data       | Closed arrival-clock aggregates over WebSocket.                     |
| Backtest data   | Custom data with modeled interval-close availability.               |
| Instrument      | Binance BTCUSDT definition, with verified IDs for selected markets. |

See the [integration guide] for dataset coverage, intervals, clocks, and entitlement limits.

## Configuration

Set `api_key` in `AperiodicDataClientConfig` or export `APERIODIC_API_KEY` before constructing
a client or loader. Register `AperiodicDataClientFactory` with the live node, then use the client ID
`APERIODIC` and the identity returned by `series.data_type()` in Rust or Python.

If a Binance client owns the same instrument definition in the node, set `publish_instrument`
to `false` on the Aperiodic client. See the [integration guide] for endpoint settings, request
bounds, timestamp and precision rules, and gap recovery.

## Feature flags

Feature flags control code inclusion for Rust builds and Python bindings.

- `examples`: Enables the live-node data tester.
- `extension-module`: Builds as a Python extension module.
- `fuzz`: Enables the structured JSON and Parquet fuzz targets.
- `high-precision`: Enables
  [high-precision mode](https://nautilustrader.io/docs/nightly/getting_started/installation/#precision-mode)
  to use 128-bit Nautilus price, quantity, and money types.
- `python`: Enables Python bindings for configuration, the live-node factory, the standalone
  history loader, the dataset selector, and typed payloads through [PyO3](https://pyo3.rs).
- `simulation`: Routes time, HTTP, and WebSocket transport through deterministic simulation
  with `cfg(madsim)`.

## Documentation

- [Integration guide]
- [Rust examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/aperiodic/examples)
- [Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/aperiodic)
- [Aperiodic API reference](https://aperiodic.io/api-docs?ref=nautilus)
- [Aggregate wire evidence](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/aperiodic/test_data/README.md)
- [NautilusTrader configuration](https://nautilustrader.io/docs/nightly/concepts/configuration/)

Run `cargo doc --locked -p nautilus-aperiodic --features python --no-deps` in the workspace to build
the Rust API reference.

## License

Licensed under the [GNU Lesser General Public License v3.0](https://www.gnu.org/licenses/lgpl-3.0.en.html).

---

NautilusTrader™ is developed and maintained by Nautech Systems, a technology
company specializing in the development of high-performance trading systems.
For more information, visit <https://nautilustrader.io>.

Use of this software is subject to the [Disclaimer](https://nautilustrader.io/legal/disclaimer/).

<img src="https://github.com/nautechsystems/nautilus_trader/raw/develop/assets/nautilus-logo-white.png" alt="NautilusTrader logo" width="300" height="auto"/>

© 2015-2026 Nautech Systems Pty Ltd. All rights reserved.

[integration guide]: https://nautilustrader.io/docs/nightly/integrations/aperiodic/
