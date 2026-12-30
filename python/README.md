# NautilusTrader Python package

This directory contains the `nautilus_trader` Python package. Rust core bindings are exposed
through PyO3.

## Project structure

```
python/
├── README.md                   # This file
├── generate_docstrings.py      # Copies Rust doc comments to PyO3 wrappers
├── generate_stubs.py           # Generates Python type stubs from Rust bindings
├── pyproject.toml              # Maturin build configuration
├── uv.lock                     # Dependency lock file
├── tests/
│   ├── conftest.py             # Shared pytest fixtures
│   ├── unit/
│   │   ├── common/actor.py     # Test actor/strategy/algorithm fixtures
│   │   └── test_live_node.py   # LiveNode registration tests
│   └── acceptance/             # Acceptance tests
└── nautilus_trader/
    ├── __init__.py             # Re-exports from _libnautilus
    ├── _libnautilus/            # Compiled Rust extension (created by the build)
    ├── core/
    │   ├── __init__.py         # Re-exports from _libnautilus.core
    │   └── __init__.pyi        # Type stubs (auto-generated)
    ├── model/
    │   ├── __init__.py         # Re-exports from _libnautilus.model
    │   └── __init__.pyi        # Type stubs (auto-generated)
    └── ...                     # Other submodules follow the same pattern
```

## Build targets

From the repository root:

```bash
make build-debug  # Compile and install into python/.venv (debug mode)
make py-stubs     # Regenerate type stubs and docstrings
make pytest       # Run Python tests
```

## Development setup

### Prerequisites

- Rust toolchain (via `rustup`)
- Python 3.13-3.15
- `patchelf` (Linux only) for setting rpath on the compiled extension

### Quick start

From the repository root:

```bash
make build-debug
```

This compiles the Rust extension and installs it into the project environment (`python/.venv`). Run
it again after Rust changes.

To select a Python version or install documentation dependencies, see
[environment setup](../docs/developer_guide/environment_setup.md#1-install-dependencies).

## How it works

1. **Build**: `maturin develop` compiles all Rust code into a single extension module
   under `nautilus_trader/_libnautilus/`.
2. **Re-exports**: Each submodule's `__init__.py` re-exports components from `_libnautilus`.
3. **Type stubs**: `.pyi` files provide type information for IDEs and `ty`.
4. **Docstrings**: `generate_docstrings.py` copies `///` doc comments from the Rust source
   to PyO3 wrappers, so `__doc__` stays in sync without manual duplication.

## Usage

```python
from nautilus_trader.core import UUID4

UUID4()
```

## Installation

### From source

```bash
git clone https://github.com/nautechsystems/nautilus_trader.git
cd nautilus_trader
make build
```

### Development wheels (pre-release)

CI publishes development wheels on successful `develop` and `nightly` builds.

To install one, replace `<version>` with its complete version from the
[package index](https://packages.nautechsystems.io/simple/nautilus-trader/index.html):

```bash
uv pip install "nautilus_trader==<version>" --index-url=https://packages.nautechsystems.io/simple
```

| Platform           | Python    | Develop | Nightly |
| :----------------- | :-------- | :------ | :------ |
| `Linux (x86_64)`   | 3.13-3.15 | ✓       | ✓       |
| `Linux (ARM64)`    | 3.13-3.15 | -       | ✓       |
| `macOS (ARM64)`    | 3.13-3.15 | -       | ✓       |
| `Windows (x86_64)` | 3.13-3.15 | -       | ✓       |

The nightly merge builds and tests wheels on every listed platform.

The `--pre` flag alone can install a release candidate instead, because `2.0.0rcN` sorts above
`2.0.0aYYYYMMDD` and `2.0.0.devYYYYMMDD+run`. Run this command outside the NautilusTrader source
checkout so the repository's `exclude-newer` uv policy does not filter out newly published wheels. The
installed package imports as `nautilus_trader`.

Build from source inside a checkout, when a wheel is not available for your platform, or when you
need local Rust changes:

```bash
make build-debug
```

## Testing

Tests live in `tests/` and require a built extension module.

```bash
make build-debug  # Build first
make pytest       # Run tests
```

Use pytest-style free functions and fixtures. Do not use test classes.
Importable test fixtures (actors, strategies, algorithms) live in `tests/unit/common/actor.py`.

## Type stubs

[`nautilus-pyo3-stubgen`](../crates/pyo3-stubgen/README.md) generates type stubs (`.pyi` files).
To regenerate them after modifying Rust bindings, run:

```bash
make py-stubs
```

This runs `generate_docstrings.py` first to copy doc comments from Rust source to PyO3
wrappers, then generates the `.pyi` stub files.
