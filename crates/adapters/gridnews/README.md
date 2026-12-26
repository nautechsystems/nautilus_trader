# nautilus-gridnews

[![build](https://github.com/nautechsystems/nautilus_trader/actions/workflows/build.yml/badge.svg?branch=develop)](https://github.com/nautechsystems/nautilus_trader/actions/workflows/build.yml)
![license](https://img.shields.io/github/license/nautechsystems/nautilus_trader?color=blue)
[![Discord](https://img.shields.io/badge/Discord-%235865F2.svg?logo=discord&logoColor=white)](https://discord.gg/NautilusTrader)

[NautilusTrader](https://nautilustrader.io) adapter for
historical [GridNews](https://www.gridnews.io/docs/introduction?ref=nautilus) search
and live WebSocket subscriptions.

The adapter delivers financial news articles and press releases as `GridNewsEvent` custom data
through one live data client, with optional Python bindings. It has no execution client.

## NautilusTrader

[NautilusTrader](https://nautilustrader.io) is an open-source, production-grade, Rust-native trading engine
with a deterministic, event-driven architecture for multi-asset, multi-venue systems.

The system spans research, simulation, and live execution, providing research-to-live semantic parity.

## Capabilities and limits

| Capability        | Support                                                                    |
| ----------------- | -------------------------------------------------------------------------- |
| Historical search | Keyword and symbol filters by provider ordering time (`published_at`).     |
| Live data         | One symbol per client over WebSocket, with cursor replay after disconnect. |
| Gap recovery      | Catalog backfill from the last catalog time within the last seven days.    |
| News events       | Articles, press releases, and other provider kinds with provider clocks.   |

See the [integration guide] for search coverage, recovery rules, limits, and troubleshooting.

## Configuration

Set `api_key` in `GridNewsDataClientConfig` or export `GRIDNEWS_API_KEY` before constructing a
client. Register `GridNewsDataClientFactory` with the live node, then send GridNews commands with
the registered client ID and the `GridNewsEvent` data type in Rust or Python. See the
[integration guide] for endpoint settings and request and subscription parameters.

## Feature flags

Feature flags control code inclusion for Rust builds and Python bindings.

- `extension-module`: Build Python bindings for the NautilusTrader extension.
- `python`: Expose the live-node config, factory, and news event types through PyO3.
- `simulation`: Run the REST and WebSocket transports and adapter tasks under deterministic
  simulation.

## Documentation

- [Integration guide]
- [Rust examples](examples/)
- [Python examples](../../../examples/live/gridnews/)
- [GridNews API documentation](https://www.gridnews.io/docs/introduction?ref=nautilus)

Run `cargo doc --locked -p nautilus-gridnews --features python --no-deps` in the workspace to build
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

[integration guide]: ../../../docs/integrations/gridnews.md
