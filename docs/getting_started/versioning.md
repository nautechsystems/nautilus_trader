# Versioning

This policy starts with the final `2.0.0` release. We aim to release every two weeks, though
larger or experimental features can cause delays.

## API stability

Patch releases preserve public API compatibility. Development builds and pre-releases can break
compatibility without notice.

- The [public Python API](../concepts/python.md#public-api-contract) covers Rust bindings in the generated
  stubs and documented client, provider, and importable configuration classes. It includes interfaces
  and configuration for [stable integrations](../integrations/index.md#status).
- Rust crates use independent `0.x` versions. Stable crates follow this policy even when published with
  a Python release candidate. See the [minimum supported Rust version](../concepts/rust.md#project-setup).

Features marked experimental and venue-specific APIs in beta integrations can change without notice.
Shared Python interfaces remain covered.

## Breaking changes

Release notes explain each breaking change and how to migrate.

### Examples

- Renaming a strategy callback or requiring a new argument.
- Changing documented behavior through a new configuration default.
- Changing a public Rust signature or adding a required trait method.

### Grace period

NautilusTrader `2.1.0` and `2.2.0` may break compatibility without advance notice.
For Rust, this grace period covers only minor releases published with those two final versions.
**From `2.3.0`, breaking API changes require advance notice.**

### Deprecation period

After notice in a stable release, we support the old API through at least the next minor series,
even during the grace period. Count only stable minor releases of the affected package or crate.

| Deprecated in  | Works through at least |
| -------------- | ---------------------- |
| Python `2.1.x` | `2.2.x`                |
| Rust `0.72.x`  | `0.73.x`               |

### Deprecation warnings

Release notes and API documentation give the deprecation version and migration steps.
We never name a removal version.

- In **Python**, we issue a `DeprecationWarning` when we can detect use. Enable these warnings in tests.
- In **Rust**, we mark items with `#[deprecated]` for compiler warnings.

Release notes give advance notice when no item can carry a warning, as with new required trait methods.

### Exceptions

We may shorten or waive notice only if waiting the full period would block a critical correctness
fix, pose a security or trading safety risk, or miss a mandatory venue deadline.
Release notes explain the reason, impact, and required actions.

## Trading behavior and stored data

[Release notes](https://github.com/nautechsystems/nautilus_trader/blob/develop/RELEASES.md)
describe changes affecting backtests, live execution, or stored data. Check each release since
your installed version. Even a patch that restores documented behavior can change trading results.

| Area         | What can change                                 | Before upgrading                                                   |
| ------------ | ----------------------------------------------- | ------------------------------------------------------------------ |
| Backtesting  | Fill simulation, event ordering, fees, rounding | Compare orders, fills, positions, and PnL on identical inputs.     |
| Live trading | Order handling, risk checks, reconciliation     | Check venue settings and test affected order flows before restart. |
| Stored data  | Catalog schemas, field types, timestamp formats | Check source format support and verify migrated data.              |

Compatible updates preserve field meanings, exact numeric values, identities, and timestamps.
Incompatible changes require a documented migration for supported source formats.
Readers must never silently reinterpret old data. A release number alone cannot identify a
[catalog schema](../how_to/migrate_parquet_catalog.md#schema-identification-and-compatibility).
