# Installation

NautilusTrader is officially supported for Python 3.13-3.15 on the following 64-bit platforms:

| Operating System | Supported Versions | CPU Architecture |
| ---------------- | ------------------ | ---------------- |
| Linux (Ubuntu)   | 22.04 and later    | x86_64           |
| Linux (Ubuntu)   | 22.04 and later    | ARM64            |
| macOS            | 15.0 and later     | ARM64            |
| Windows Server   | 2022 and later     | x86_64           |

:::note
NautilusTrader may work on other platforms, but only those listed above are regularly used by developers and tested in CI.
:::

NautilusTrader follows the
[Python support window in Scientific Python SPEC 0](https://scientific-python.org/specs/spec-0000/).
Each Python minor version is supported for three years after its initial release. Support normally
ends in the first NautilusTrader release after that window and after the replacement Python version
passes compatibility checks.

Continuous CI coverage comes from the GitHub Actions runners we build on:

- `Linux (Ubuntu)` builds currently pin to `ubuntu-22.04` to keep glibc 2.35 compatibility even as `ubuntu-latest` moves ahead.
- `macOS (ARM64)` nightly wheels build on `macos-latest`, and stable wheels build on `depot-macos-26`.
- `Windows (x86_64)` builds currently pin to `windows-2022` to keep the toolchain stable.

On Linux, check glibc with `ldd --version`. The supported Ubuntu baseline uses glibc 2.35.
The wheel's `manylinux` tag gives its minimum glibc version. For example, the
[2.0.0rc12 Linux wheels](https://pypi.org/project/nautilus-trader/2.0.0rc12/#files)
use `manylinux_2_34` for glibc 2.34 or newer.

For PyPI binary wheels, use Python 3.13-3.15. Install [nautilus_trader](https://pypi.org/project/nautilus_trader/)
in a virtual environment to isolate dependencies.

**There are two supported ways to install**:

1. Pre-built binary wheel from PyPI *or* the Nautech Systems package index.
2. Build from source.

:::tip
We highly recommend installing using the [uv](https://docs.astral.sh/uv) package manager with a "vanilla" CPython.

Conda and other Python distributions *may* work but aren't officially supported.
:::

## From PyPI

:::warning[Install the 2.x wheel for these docs]
This documentation covers NautilusTrader 2.x. Without `--pre`, the installer can select a
compatible stable 1.x release. Its Python API differs, so the examples can fail with
`ImportError` or `TypeError`. Pass `--pre` until `2.0.0` is released and confirm that
`python -c "import nautilus_trader; print(nautilus_trader.__version__)"` reports a `2.` version.
:::

NautilusTrader publishes 2.x release-candidate wheels to PyPI using `2.0.0rcN` versions while final
validation is in progress. To install the latest
[nautilus_trader](https://pypi.org/project/nautilus_trader/) binary wheel (or sdist package):

```bash
uv pip install -U --pre nautilus_trader
```

The `--pre` flag allows release candidates even when a stable release supports your Python version.
The installed import name is still `nautilus_trader`.

:::warning
We do not recommend release candidates for production environments, such as live trading
controlling real capital.
:::

Run this command outside the checkout's `python/` directory and its subdirectories.
The `exclude-newer` policy in `python/pyproject.toml` can filter out newly published wheels.
To use local code, follow [Build Python from source](#7-build-python-from-source).

PyPI wheels target Python 3.13-3.15.
Build from source when you need local Rust changes, a debug build, or a platform wheel that is not available.

### Match examples to your build

Use examples from the Git tag that matches your installed release. For example, the
[`2.0.0rc12` backtests](https://github.com/nautechsystems/nautilus_trader/tree/v2.0.0rc12/docs/getting_started)
register built-in components by name. The `develop` examples import `EmaCross` and `TwapAlgorithm`
directly. Those imports fail on `2.0.0rc12` even though the package version starts with `2.`.

For examples from `develop`, use a matching [development wheel](#development-wheels) or
[build from the same checkout](#from-source). After a source build, run the examples with
`uv run --project python --no-sync python` from the repository root.

### Stable 1.x wheels

To install the latest compatible stable 1.x wheel, select 1.x explicitly.
[Version 1.231.0](https://pypi.org/project/nautilus-trader/1.231.0/) supports Python 3.12-3.14.
On Python 3.15, omitting `--pre` alone can still select a 2.x release candidate.
The 1.231.0 macOS wheels need macOS 26 or later. On macOS 15 with Python 3.12-3.14, the following
command selects 1.230.0.

```bash
uv pip install -U --prerelease disallow --only-binary nautilus-trader "nautilus_trader<2"
```

A 1.x install cannot run the examples on these pages. See
[Migrate from v1 to v2](https://github.com/nautechsystems/nautilus_trader/blob/develop/MIGRATION_V2.md)
for the API differences.

## Extras

Install the optional dependencies for Plotly-based interactive tearsheets and charts with the
`visualization` extra:

```bash
uv pip install -U --pre "nautilus_trader[visualization]"
```

## From the Nautech Systems package index

The Nautech Systems package index (`packages.nautechsystems.io`) complies with
[PEP-503](https://peps.python.org/pep-0503/) and hosts both stable and development binary wheels
for `nautilus_trader`.
This enables users to install either the latest stable release or pre-release versions for testing.

### Stable wheels

Stable wheels match the official PyPI releases. Use `--extra-index-url` so uv can fetch
dependencies from PyPI. With only the Nautech Systems index, uv can skip 1.x because its
dependencies are missing and select a development wheel even without `--pre`.

Use this command for the latest compatible stable 1.x wheel on Python 3.12-3.14.

```bash
uv pip install -U --prerelease disallow "nautilus_trader<2" --extra-index-url=https://packages.nautechsystems.io/simple
```

:::tip
To install a specific 2.x release candidate, omit `--prerelease disallow` and pin the version.
This example installs `2.0.0rc12`.

```bash
uv pip install -U "nautilus_trader==2.0.0rc12" --extra-index-url=https://packages.nautechsystems.io/simple
```

:::

### Development wheels

The main package index publishes development wheels for Python 3.13-3.15 from both the `nightly`
and `develop` branches, allowing users to test features and fixes ahead of stable releases.

This process also helps preserve compute resources and provides easy access to the exact binaries tested in CI pipelines,
while adhering to [PEP-440](https://peps.python.org/pep-0440/) versioning standards:

- `develop` wheels use the version suffix `.devYYYYMMDD+run`.
- `nightly` wheels use `.devYYYYMMDD` when the base version is already a pre-release, and
  `aYYYYMMDD` otherwise.

| Platform           | Develop | Nightly |
| :----------------- | :------ | :------ |
| `Linux (x86_64)`   | ✓       | ✓       |
| `Linux (ARM64)`    | -       | ✓       |
| `macOS (ARM64)`    | -       | ✓       |
| `Windows (x86_64)` | -       | ✓       |

:::warning
We do not recommend using development wheels in production environments, such as live trading
controlling real capital.
:::

To install a development wheel, replace `<version>` with its complete version from the
[available versions](#available-versions):

```bash
uv pip install -U "nautilus_trader==<version>" --index-url=https://packages.nautechsystems.io/simple
```

The `--pre` flag alone installs the highest compatible version. That version can be a release candidate,
because `2.0.0rcN` sorts above `2.0.0aYYYYMMDD` and `2.0.0.devYYYYMMDD+run`.

The installed import name is still `nautilus_trader`. Run this command outside the checkout's
`python/` directory and its subdirectories to avoid the [uv version filter](#uv-resolves-an-older-version-inside-the-repository).
Build from source when you need local Rust changes, a debug build, or a platform wheel that is not available.

### Available versions

You can view all available versions of `nautilus_trader` on the [package index](https://packages.nautechsystems.io/simple/nautilus-trader/index.html).

To programmatically request and list available versions:

```bash
curl -s https://packages.nautechsystems.io/simple/nautilus-trader/index.html | grep -o '<a href="[^"#]*' | sed 's/<a href="//' | sort
```

### Branch updates

- `develop` branch wheels (`.devYYYYMMDD+run`): Build and publish continuously with every merged commit.
- `nightly` branch wheels (`.devYYYYMMDD` or `aYYYYMMDD`): Build and publish daily when we
  automatically merge the `develop` branch at **14:00 UTC** (if there are changes).

### Retention policies

- `develop` branch wheels: We retain only the most recent wheel build.
- `nightly` branch wheels: We retain only the 30 most recent publication dates per platform.

### Verifying build provenance

All release artifacts published by the project carry cryptographic attestations
generated by the CI/CD pipeline:

- Python wheels and source distribution (PyPI, GitHub Releases, Nautech Systems package index): [SLSA](https://slsa.dev/) build provenance.
- Docker images (`ghcr.io/nautechsystems/nautilus_trader`, `ghcr.io/nautechsystems/jupyterlab`): keyless [cosign](https://github.com/sigstore/cosign) signatures plus SPDX SBOM attestations.

Both are issued via [Sigstore](https://www.sigstore.dev/) and bound to a specific
commit SHA, so verification ensures the artifact was produced by the official
NautilusTrader GitHub Actions workflow and has not been tampered with since.

For step-by-step verification commands, see [Verifying releases](https://github.com/nautechsystems/nautilus_trader/blob/develop/SECURITY.md#verifying-releases) in `SECURITY.md`.

:::info
Verification requires the [GitHub CLI](https://cli.github.com/) (`gh`) for Python artifacts
and [cosign](https://github.com/sigstore/cosign) for Docker images.
Development wheels from `develop` and `nightly` branches are also attested.
:::

## From source

The steps below use Git, Bash, GNU Make, and uv. You can also install with pip after installing
the build dependencies in `python/pyproject.toml`.

- On Ubuntu, install the [platform tools](../developer_guide/environment_setup.md#quick-setup)
  before you start, including `build-essential`, `curl`, `git`, `make`, and `pkg-config`.
- On macOS, run `xcode-select --install` for the command line tools.
- On Windows, install Git for Windows and GNU Make. Use Git Bash for the Bash commands and
  PowerShell for the Windows steps. Check that `make --version` works in Git Bash.

### 1. Install rustup

Install [rustup](https://rustup.rs/) (the Rust toolchain installer):

```bash tab="Linux/macOS"
curl https://sh.rustup.rs -sSf | sh
```

```powershell tab="Windows"
# Download and install rustup-init.exe from https://win.rustup.rs/x86_64
# Also install "Desktop development with C++" via Build Tools for Visual Studio 2022
```

Verify: `rustc --version`

### 2. Enable cargo

Enable `cargo` in the current shell:

```bash tab="Linux/macOS"
source $HOME/.cargo/env
```

```powershell tab="Windows"
# Start a new PowerShell session
```

### 3. Install clang

Install [clang](https://clang.llvm.org/) (a C language frontend for LLVM). On Linux this also installs [lld](https://lld.llvm.org/), which is configured as the Rust linker for faster builds:

```bash tab="Linux"
sudo apt-get install clang lld
```

```powershell tab="Windows"
# 1. Add Clang via Visual Studio Installer:
#    Modify > C++ Clang tools for Windows (latest) > Modify
# 2. Add to PATH:
[System.Environment]::SetEnvironmentVariable('path', "C:\Program Files\Microsoft Visual Studio\2022\BuildTools\VC\Tools\Llvm\x64\bin\;" + $env:Path,"User")
```

Verify: `clang --version`

### 4. Install uv

Install [uv](https://docs.astral.sh/uv/getting-started/installation):

```bash tab="Linux/macOS"
curl -LsSf https://astral.sh/uv/install.sh | sh
```

```powershell tab="Windows"
irm https://astral.sh/uv/install.ps1 | iex
```

### 5. Clone and sync dependencies

Clone the source with `git`, then sync its dependencies from the project root:

```bash
git clone --branch develop --depth 1 https://github.com/nautechsystems/nautilus_trader
cd nautilus_trader
make sync
```

To select Python 3.15 or install documentation dependencies, see
[environment setup](../developer_guide/environment_setup.md#1-install-dependencies).

For development hosts and CI runner images, see the
[single source of truth for versions](../developer_guide/environment_setup.md#single-source-of-truth-for-versions)
before installing pinned tools.

:::note
The `--depth 1` flag fetches just the latest commit for a faster, lightweight clone.
:::

### 6. Set environment variables

The uv project environment lives at `python/.venv`, beside `python/pyproject.toml`. Run direct uv
project commands from `python/` or pass `--project python` from the repository root.

Set environment variables for PyO3 compilation (Linux and macOS only). Run these commands from
the repository root after `make sync` in Bash or Zsh. For Fish commands, see the developer guide's
[environment setup](../developer_guide/environment_setup.md#4-configure-environment-variables).
Set `PYO3_PYTHON` in each shell to this checkout's `python/.venv/bin/python`; replace any saved
export that still points to the root `.venv/bin/python`.

```bash
# Set the Python executable path for PyO3
export PYO3_PYTHON="$PWD/python/.venv/bin/python"

# Linux only: Set the library path for the uv-managed Python runtime
PYTHON_LIB_DIR="$("$PYO3_PYTHON" -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')"
export LD_LIBRARY_PATH="$PYTHON_LIB_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

# Required for Rust tests when using uv-installed Python
export PYTHONHOME="$("$PYO3_PYTHON" -c 'import sys; print(sys.base_prefix)')"
```

:::note
The `LD_LIBRARY_PATH` export is Linux-specific and not needed on macOS.

The `PYTHONHOME` variable is required when running `make cargo-test` with a `uv`-installed Python.
Without it, tests that depend on PyO3 may fail to locate the Python runtime.
:::

### 7. Build Python from source

This path builds the PyO3 package from the `python/` directory and installs it into `python/.venv`.
Use it from a NautilusTrader source checkout when a development wheel is not available for your
platform or when you need local Rust changes.

From the repository root:

```bash
make build-debug
```

This target syncs the development dependencies in `python/.venv` and builds the Rust extension with
maturin. It uses `target/` for Cargo artifacts. Use `make py-stubs` to regenerate the Python type stubs.

Run a Python example with the project environment:

```bash
uv run --project python --no-sync python examples/live/lighter/data_tester.py
```

The script connects to Lighter Testnet and starts streaming market data; stop it with Ctrl+C.

For direct commands and test targets, see the [Python package README][python-readme].

[python-readme]: https://github.com/nautechsystems/nautilus_trader/blob/develop/python/README.md

## From GitHub release

To install a binary wheel from GitHub, first navigate to the [releases](https://github.com/nautechsystems/nautilus_trader/releases)
list and open the release matching the version you want.
Download the appropriate `.whl` for your operating system and Python version, then run:

```bash
uv pip install <file-name>.whl
```

## Troubleshooting

### Documentation examples fail to import

```text
ImportError: cannot import name 'OrderSide' from 'nautilus_trader.model'
ImportError: cannot import name 'BacktestEngine' from 'nautilus_trader.backtest'
TypeError: Struct types cannot define __init__
```

These errors can occur when running 2.x documentation against a 1.x install. If a 2.x install
also fails to import a built-in strategy or algorithm, [match the examples to your build](#match-examples-to-your-build).
Check the installed version:

```bash
python -c "import nautilus_trader; print(nautilus_trader.__version__)"
```

A `1.` version means the resolver picked the stable line. Reinstall with `--pre`:

```bash
uv pip install -U --pre nautilus_trader
```

The 1.x and 2.x Python APIs are not interchangeable. See
[Migrate from v1 to v2](https://github.com/nautechsystems/nautilus_trader/blob/develop/MIGRATION_V2.md)
when porting a 1.x application.

### uv resolves an older version inside the repository

When uv discovers `python/pyproject.toml`, its `exclude-newer` policy hides releases from
the last seven days for reproducible development. Activate a separate virtual environment
and run `uv pip install` from outside the checkout or from its root without `--project python`.
For development in `python/.venv`,
[build from source](#from-source).

### Wheel not found for your platform

Check that you use Python 3.13-3.15 for 2.x wheels and a platform listed at the top of this page.
On Linux, compare `ldd --version` with the wheel's `manylinux` tag. If no wheel matches,
[build from source](#from-source).

## Versioning and releases

See [Versioning](versioning.md) for API compatibility, deprecations, and upgrade guidance.

## Redis

Using [Redis](https://redis.io) with NautilusTrader is **optional** and only required if configured as the backend for a cache database or [message bus](../concepts/message_bus.md).

:::info
The minimum supported Redis version is 6.2 (required for [streams](https://redis.io/docs/latest/develop/data-types/streams/) functionality).
:::

For a quick setup, we recommend using a [Redis Docker container](https://hub.docker.com/_/redis/). You can find an example setup in the `.docker` directory,
or run the following command to start a container:

```bash
docker run -d --name redis -p 127.0.0.1:6379:6379 redis:latest
```

This command will:

- Pull the latest version of Redis from Docker Hub if it's not already downloaded.
- Run the container in detached mode (`-d`).
- Name the container `redis` for easy reference.
- Publish Redis on `127.0.0.1:6379` for local connections.

To manage the Redis container:

- Start it with `docker start redis`
- Stop it with `docker stop redis`

:::tip
We recommend using [Redis Insight](https://redis.io/insight/) as a GUI to visualize and debug Redis data efficiently.
:::

## Precision mode

NautilusTrader supports two precision modes for its core value types (`Price`, `Quantity`, `Money`),
which differ in their internal bit-width and maximum decimal precision.

- **High-precision**: 128-bit integers with up to 16 decimals of precision, and a larger value range.
- **Standard-precision**: 64-bit integers with up to 9 decimals of precision, and a smaller value range.

:::note
By default, the official Python wheels ship in high-precision (128-bit) mode on all supported platforms.

For pure Rust crates, high-precision works on all platforms (including Windows) since Rust handles
`i128`/`u128` via software emulation. The `nautilus-model` crate defaults to standard precision.
Other crates can enable `high-precision` through their default features, including
`nautilus-binance` and `nautilus-bybit`.
:::

:::note
Performance benchmarks comparing the modes are pending.
:::

### Build configuration

The precision mode is selected at compile time through the `high-precision` Rust feature flag.
The Python package enables this flag in the maturin build features (see `python/pyproject.toml`),
so source builds default to high-precision. For a standard-precision (64-bit) Python build,
remove `high-precision`, `defi`, and `hypersync` from the maturin feature list.
HyperSync enables DeFi, which requires high precision. Rebuild and verify that the
maximum decimal precision is 9.

```bash
make build-debug
uv run --project python --no-sync python -c "from nautilus_trader.model import FIXED_PRECISION; print(FIXED_PRECISION)"
```

### Rust feature flag

To enable high-precision (128-bit) mode in Rust, add the `high-precision` feature to your `Cargo.toml`:

```toml
[dependencies]
nautilus-model = { version = "*", features = ["high-precision"] }
```

:::info
See the [Value Types](../concepts/overview.md#value-types) specifications for more details.
:::
