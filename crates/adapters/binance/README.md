# nautilus-binance

[![build](https://github.com/nautechsystems/nautilus_trader/actions/workflows/build.yml/badge.svg?branch=master)](https://github.com/nautechsystems/nautilus_trader/actions/workflows/build.yml)
[![Documentation](https://img.shields.io/docsrs/nautilus-binance)](https://docs.rs/nautilus-binance/latest/nautilus_binance/)
[![crates.io version](https://img.shields.io/crates/v/nautilus-binance.svg)](https://crates.io/crates/nautilus-binance)
![license](https://img.shields.io/github/license/nautechsystems/nautilus_trader?color=blue)
[![Discord](https://img.shields.io/badge/Discord-%235865F2.svg?logo=discord&logoColor=white)](https://discord.gg/NautilusTrader)

[NautilusTrader](https://nautilustrader.io) adapter for the
[Binance](https://www.binance.com) cryptocurrency exchange.

The `nautilus-binance` crate provides client bindings (HTTP & WebSocket) and data models
for the official **Binance API**. Live data and execution clients are available for:

- Global Spot (api.binance.com) and Binance US Spot (api.binance.us)
- USD-M Futures (fapi.binance.com)
- COIN-M Futures (dapi.binance.com)

The crate also includes shared enums, endpoint constants, URL routing, and credential
plumbing for adjacent Binance surfaces such as Margin and European Options. Those
surfaces do not have live data or execution clients in this crate.

The official Binance API reference can be found at <https://developers.binance.com/en/docs/>.

## NautilusTrader

[NautilusTrader](https://nautilustrader.io) is an open-source, production-grade, Rust-native trading engine
with a deterministic, event-driven architecture for multi-asset, multi-venue systems.

The system spans research, simulation, and live execution, providing research-to-live semantic parity.

## Configuration

See the [integration guide](../../../docs/integrations/binance.md) for client settings,
credentials, and connection setup.

### Authentication

- **Public market data.** Spot JSON and Futures market data need no credentials.
- **Global Spot.** SBE streams and execution require Ed25519. Global Spot execution uses the
  WebSocket API for private events even when orders go over HTTP.
- **Request signing.** The adapter supports Ed25519 and HMAC-SHA256 for signed REST requests and
  USD-M WebSocket orders. Binance US and COIN-M use HTTP for orders. The adapter does not support RSA.

See [Key types](../../../docs/integrations/binance.md#key-types) for the requirements by transport.

Generate an Ed25519 keypair and register it with Binance:

```bash
# Generate private key (PKCS#8 PEM format)
openssl genpkey -algorithm ed25519 -out binance_ed25519_private.pem

# Extract public key for Binance registration
openssl pkey -in binance_ed25519_private.pem -pubout -out binance_ed25519_public.pem
```

Set credentials via environment variables:

```bash
export BINANCE_API_KEY="your-api-key-from-binance"
export BINANCE_API_SECRET="$(cat binance_ed25519_private.pem)"
```

## Feature flags

Feature flags control code inclusion for Rust builds and Python bindings:

- `arrow`: Enables Apache Arrow data support.
- `examples`: Enables the crate's example binaries.
- `extension-module`: Builds as a Python extension module.
- `high-precision` (default): Enables
  [high-precision mode](https://nautilustrader.io/docs/nightly/getting_started/installation/#precision-mode)
  to use 128-bit value types.
- `python`: Enables Python bindings from [PyO3](https://pyo3.rs).

## Integrator attribution

Spot and Futures execution clients and HTTP clients that build orders from Nautilus types encode
supported client order IDs with NautilusTrader's Link and Trade integration prefix. Raw HTTP and
WebSocket API trading clients preserve caller-supplied IDs.

See [attribution details](../../../docs/integrations/binance.md#link--trade).

## Documentation

- [Rust API reference](https://docs.rs/nautilus-binance)
- [Integration guide](../../../docs/integrations/binance.md)
- [Rust examples](examples/)
- [Python examples](../../../examples/live/binance/)

## License

The source code for NautilusTrader is available on GitHub under the [GNU Lesser General Public License v3.0](https://www.gnu.org/licenses/lgpl-3.0.en.html).

---

NautilusTrader™ is developed and maintained by Nautech Systems, a technology
company specializing in the development of high-performance trading systems.
For more information, visit <https://nautilustrader.io>.

Use of this software is subject to the [Disclaimer](https://nautilustrader.io/legal/disclaimer/).

<img src="https://github.com/nautechsystems/nautilus_trader/raw/develop/assets/nautilus-logo-white.png" alt="logo" width="300" height="auto"/>

© 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
