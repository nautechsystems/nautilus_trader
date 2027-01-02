# Environment Setup

Use an editor with current Rust and Python language support, such as PyCharm or Visual Studio Code.
For VS Code, see [Python editor settings](#python-editor-settings).

[uv](https://docs.astral.sh/uv) is the preferred tool for handling all Python virtual environments and dependencies.

[prek](https://github.com/j178/prek) is used to automatically run various pre-commit checks, auto-formatters, and linting tools at commit.

Source builds and the Rust crates require [Rust](https://www.rust-lang.org)
([installation guide](https://www.rust-lang.org/tools/install)).

:::info
NautilusTrader *must* compile and run on **Linux, macOS, and Windows**. Please keep portability in
mind: use `std::path::Path` in code and follow the
[shell portability policy](shell.md#define-the-portability-target) for scripts.
:::

## Setup

The following steps are for UNIX-like systems, and only need to be completed once.

### Quick setup

Use this as a compact setup path for a new Linux or macOS development machine. The detailed
sections below explain each step and cover alternatives.

Install platform tools first:

```bash tab="Ubuntu"
sudo apt-get update
sudo apt-get install -y build-essential clang lld curl git make pkg-config
```

```bash tab="macOS"
xcode-select --install
```

Then clone the repository and install the pinned project tools:

```bash
git clone --branch develop https://github.com/nautechsystems/nautilus_trader
cd nautilus_trader

curl https://sh.rustup.rs -sSf | sh
source "$HOME/.cargo/env"

curl -LsSf https://astral.sh/uv/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"

cargo install cargo-binstall --version "$(bash scripts/cargo-tool-version.sh cargo-binstall)" --locked
make install-tools
rustup toolchain install nightly --component rustfmt

make sync
source python/.venv/bin/activate

export PYO3_PYTHON="$PWD/python/.venv/bin/python"

if [ "$(uname -s)" = "Linux" ]; then
  PYTHON_LIB_DIR="$("$PYO3_PYTHON" -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')"
  export LD_LIBRARY_PATH="$PYTHON_LIB_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi

export PYTHONHOME="$("$PYO3_PYTHON" -c 'import sys; print(sys.base_prefix)')"

prek install
make build-debug
```

Windows users should follow the source installation steps in the
[installation guide](../getting_started/installation.md#from-source), then use the relevant commands
from this guide.

### 1. Install dependencies

Follow the [installation guide](../getting_started/installation.md), then sync the development and
test dependencies from the repository root:

```bash
make sync
```

Set `UV_PYTHON` to select a specific interpreter for sync, build, and test targets:

```bash
export UV_PYTHON=3.15
make sync
```

Use `make sync-python-docs` to install documentation dependencies on Python 3.13 through 3.15.

For frequent development, install a debug build of the package into `python/.venv`:

```bash
make install-debug
```

To build the Python API reference, run `make docs-python` after installing the extension.
The target syncs the docs dependencies and writes HTML to `api_reference/html/`.
Sphinx imports the installed bindings, so rerun `make build-debug` after changing them.

### 2. Install development tools

NautilusTrader pins tool versions so contributors and CI use the same versions. From the
repository root, install the tools listed below. Nightly toolchains and `cargo-hack` have
separate installation steps.

```bash
make install-tools
```

This installs:

- **Shared Cargo CLIs** pinned in `.nautilus-engineering/tools.toml`: `cargo-audit`, `cargo-binstall`,
  `cargo-deny`, `cargo-edit`, `cargo-fuzz`, `cargo-hawk`, `cargo-llvm-cov`, `cargo-machete`,
  `cargo-nextest`, `cargo-vet`, and `rust-code-analysis-cli`.
- **NautilusTrader Cargo CLIs** pinned in `Cargo.toml` under `[workspace.metadata.tools]`:
  `cargo-codspeed`, `cbindgen`, `flamegraph`, and `lychee`.
- **NautilusTrader Cargo CLI** pinned in `tools.toml`: `tokei` (line counter).
- **Prebuilt binaries** pinned in `.nautilus-engineering/tools.toml`: `prek` (pre-commit runner) and
  `osv-scanner` (vulnerability scanner).
- **Clippy and rust-analyzer** for the stable toolchain pinned in `rust-toolchain.toml`.
- **uv**, installed at the shared pinned version. The supported local uv minor series is defined in
  `python/pyproject.toml`.

To install the pinned nightly with Miri and Clippy, run the following command.

```bash
make install-nightly-tools
```

`make format` runs `cargo +nightly fmt`. Install the undated nightly toolchain with rustfmt
even if you already have the pinned nightly. Fuzz targets also need nightly because `cargo-fuzz`
uses `libfuzzer-sys` and unstable compiler flags.

```bash
rustup toolchain install nightly --component rustfmt
```

`make check-features` and `make check-docsrs` require a separate installation of `cargo-hack`.
The docs.rs check also uses the dated nightly pinned in `tools.toml`.

```bash
cargo install cargo-hack --version "$(bash scripts/cargo-tool-version.sh cargo-hack)" --locked
rustup toolchain install "$(bash scripts/tool-version.sh nightly)" --profile minimal
```

#### One-off prerequisite: cargo-binstall

`make install-tools` uses [`cargo-binstall`](https://github.com/cargo-bins/cargo-binstall) to fetch
`prek` as a prebuilt binary instead of compiling it from source. Install the shared pinned version
before the first run:

```bash
cargo install cargo-binstall --version "$(bash scripts/cargo-tool-version.sh cargo-binstall)" --locked
```

Each run of `make install-tools` updates `cargo-binstall` to the shared pin before installing the
remaining tools.

#### Single source of truth for versions

The repository manifests are the canonical source for dependency and tool versions. If a manifest-backed way
to read current version numbers exists, do not copy them into docs, runner images, or scripts.

| Source file or section                    | Defines                                                  |
| ----------------------------------------- | -------------------------------------------------------- |
| `rust-toolchain.toml`                     | Rust toolchain.                                          |
| `Cargo.toml` and `Cargo.lock`             | Rust workspace dependencies and exact resolution.        |
| `Cargo.toml` `[workspace.metadata.tools]` | NautilusTrader-specific Cargo tools.                     |
| `python/pyproject.toml`                   | Python dependencies and supported Python and uv ranges.  |
| `python/uv.lock`                          | Exact Python dependency resolution.                      |
| `.nautilus-engineering/tools.toml`        | Shared engineering tools.                                |
| `tools.toml`                              | NautilusTrader-specific tools without a native manifest. |

The shared catalog includes uv, `prek`, `pip-audit`, `osv-scanner`, and common Cargo
tools. The local catalog retains the docs.rs nightly, Miri toolchain, `pypi-attestations`,
`socket-cli`, and `tokei` pins.

The Makefile reads these via `scripts/cargo-tool-version.sh`, `scripts/tool-version.sh`, and
`scripts/uv-version.sh`, so bumping a version in the source file is the only required version
change. To check the pinned cargo tool versions against crates.io, run:

```bash
make outdated
```

### 3. Set up Git hooks

Set up the file and commit-message hooks, which run automatically when committing:

```bash
prek install
```

Rerun `prek install` after pulling a change to the configured hook types.

The Dockerfile hook installs native Hadolint in its isolated environment; it does not require Docker.

Before opening a pull-request run the formatting and lint suite locally so that CI passes on the
first attempt:

```bash
make format
make pre-commit
```

Make sure the Rust compiler reports **zero errors** -- broken builds slow everyone down.

### 4. Configure environment variables

NautilusTrader keeps its uv-managed environment at `python/.venv`, beside `python/pyproject.toml`.
This follows [uv's default project environment layout](https://docs.astral.sh/uv/concepts/projects/layout/#the-project-environment),
where uv and Python editors expect to discover the environment.

Run direct uv project commands from `python/` or pass `--project python` from the repository root.
Make targets and CI select the project themselves.

:::warning
If this checkout previously used the root `.venv`, update your shell startup files and current shell. Complete
these changes before you run Make or uv:

- Remove any `UV_PROJECT_ENVIRONMENT` export. This override takes precedence over uv's project discovery.
- Replace any `PYO3_PYTHON` export pointing to the root `.venv/bin/python` with this checkout's
  `python/.venv/bin/python`.

Editing a startup file does not update existing shells or running applications. Repeat the exports
in each shell and restart applications that inherited the old environment.
:::

**Required for Rust/PyO3 (Linux and macOS)**:

If `uv` installed Python on Linux or macOS, run `make sync` first. Then set these environment variables from
the repository root:

Use the commands for your shell. Bash and Zsh use `export` and `activate`. Fish uses `set -gx` and
`activate.fish`. Source Fish scripts only from Fish.

```bash tab="Bash / Zsh"
# Set the Python executable path for PyO3
export PYO3_PYTHON="$PWD/python/.venv/bin/python"

# Linux only: Set the library path for the uv-managed Python runtime
PYTHON_LIB_DIR="$("$PYO3_PYTHON" -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')"
export LD_LIBRARY_PATH="$PYTHON_LIB_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

# Set the Python home path (required for Rust tests)
export PYTHONHOME="$("$PYO3_PYTHON" -c 'import sys; print(sys.base_prefix)')"
```

```fish tab="Fish"
set -gx PYO3_PYTHON "$PWD/python/.venv/bin/python"

if test (uname -s) = Linux
    set -l python_lib_dir ("$PYO3_PYTHON" -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')
    set -gx LD_LIBRARY_PATH "$python_lib_dir" (string match -v "" -- $LD_LIBRARY_PATH)
end

set -gx PYTHONHOME ("$PYO3_PYTHON" -c 'import sys; print(sys.base_prefix)')
```

:::note
The `LD_LIBRARY_PATH` export is Linux-specific and not needed on macOS or Windows.

- `PYO3_PYTHON` tells PyO3 which Python interpreter to use, reducing unnecessary recompilation.
- `PYTHONHOME` is required when running `make cargo-test` with a `uv`-installed Python.
  Without it, tests that depend on PyO3 may fail to locate the Python runtime.

:::

To verify your environment is configured correctly:

```bash
python -c "import sys; print('Python:', sys.executable, sys.version)"
echo "PYO3_PYTHON: $PYO3_PYTHON"
echo "PYTHONHOME: $PYTHONHOME"
```

## Dependency management

Python dependencies are managed by [uv](https://docs.astral.sh/uv). The `[tool.uv]` section in
`python/pyproject.toml` enforces these supply chain safety settings:

- **`required-version`**: local uv commands accept any patch release in the supported minor series. If your
  local uv is outside that range, `uv lock` and `uv sync` fail with a version mismatch.
  `.nautilus-engineering/tools.toml` separately pins the exact version used by CI, Docker, pre-commit, and
  `make install-uv`. The stub and build targets sync development dependencies and enforce the same
  supported range. See
  [Generated Python artifacts](rust.md#generated-python-artifacts).
- **`exclude-newer = "7 days"`**: `uv lock` ignores package versions published within the last 7 days. This
  gives the community time to detect and quarantine compromised releases before they enter the lockfile. The
  value accepts these forms:

  - An RFC 3339 timestamp (`"2026-03-30T00:00:00Z"`).
  - A friendly duration (`"7 days"`, `"1 week"`, `"24 hours"`).
  - An ISO 8601 duration (`"P7D"`, `"P1W"`, `"PT24H"`).

  uv 0.11.8+ stores the friendly/ISO form as `exclude-newer-span` inside `python/uv.lock`. It emits a sentinel
  `exclude-newer` timestamp alongside that field for backwards compatibility. `python/uv.lock` uses that
  format.
- **`no-build-package`**: explicit list of all third-party packages locked in `python/uv.lock`. `uv` refuses
  to build any of them from source. In normal operation, uv prefers wheels, so the setting is a no-op. It
  triggers only if a listed package stops publishing wheels for the target platform. In that case, `uv lock`
  fails. It does not silently build from an sdist.

  The local workspace package is intentionally not in the list because it must be built by the workspace's own
  build backend. The list is kept in sync with `python/uv.lock` by `scripts/check-no-build-packages.sh`, which
  also runs as a pre-commit hook on changes to the lockfile or manifest.

### Bypassing the cooldown

A security patch or critical bug fix can need an immediate update. For this case, review the release. Override
`exclude-newer` for that lock operation. Prefer a package-scoped override so unrelated packages stay subject
to the 7-day default. Do not add persistent package overrides to `python/pyproject.toml`.

All forms accept a timestamp, friendly duration, or ISO duration. Package overrides additionally accept
`false` to exempt a package from the cooldown entirely.

```bash
# Shorten the cooldown for a single package (friendly duration)
uv lock --project python --exclude-newer-package "somepackage=1 day"

# Pin a single package to an absolute cutoff
uv lock --project python --exclude-newer-package "somepackage=2026-03-30T00:00:00Z"

# Exempt a single package from the cooldown entirely
uv lock --project python --exclude-newer-package "somepackage=false"

# Disable the cooldown for the whole resolution after reviewing every newly eligible package
uv lock --project python --exclude-newer "0 seconds"
```

The CLI flag overrides the `python/pyproject.toml` value for that invocation only. The config
remains unchanged for subsequent runs.

### Updating uv

To support a new uv minor series, change `required-version` in `python/pyproject.toml`. To update the exact
project version within that range:

1. Update Nautilus Engineering's `[uv].version`.
1. Sync the shared catalog.
1. Update the `rev` in `.pre-commit-config.yaml`.
1. Update each digest-pinned uv Docker image.
1. Run `make install-uv` to install the project version locally.

### Rust dependency cooldown

Cargo applies `registries.crates-io.min-publish-age` from `.cargo/config.toml` during dependency
resolution. Keep its duration aligned with `[workspace.metadata.cooldown].days` in `Cargo.toml`.
Cargo exempts versions already in `Cargo.lock`, so the repository also checks resolved lockfiles.

The Cargo cooldown check rejects resolved registry versions published within the window set by
`[workspace.metadata.cooldown]` in `Cargo.toml`. It checks every tracked `Cargo.lock` file,
including versions already committed or pulled from another branch, before dependency build scripts
or procedural macros can run.

The check runs at these points:

- **Builds**: every Make target that can compile Rust depends on `check-cargo-cooldown`. That
  covers the build, stub, check, Clippy, test, coverage, documentation, benchmark, Docker, and
  local CLI install targets. Compilation waits for the check, including under parallel Make.
- **Pre-commit**: the `cargo-cooldown` hook runs when a commit stages a `Cargo.toml` or
  `Cargo.lock` file, `.supply-chain/crate-dates.json`, or `scripts/check-cargo-cooldown.sh`.
- **CI**: the pre-commit job runs `prek run --all-files`, and jobs that build through Make targets
  run the check first.
- **On demand**: `make check-cargo-cooldown` runs the same full check.
- **Dependency updates**: `make cargo-update` restores the prior version of each fresh upgrade that
  is not allowed.

Make compilation targets also pass `--locked`, so Cargo fails rather than resolve versions the
check has not seen.

A version inside the cooldown window requires both an exact entry in `[workspace.metadata.cooldown.allow]` and
a matching cargo-vet audit. For an approved fresh resolution, set
`CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow` for the update command; the lockfile check still requires
the allowance and audit. Unsupported registries fail the check. Publication dates come from the committed
database at `.supply-chain/crate-dates.json`. Recorded dates are trusted offline. Versions missing from the
database are looked up on crates.io and fail closed when the registry is unreachable. A clean Git diff does
not establish that dependencies are old enough.

A branch could add a backdated database entry beside the version it introduces. The
`trusted-base = "origin/develop"` setting closes that gap: the check re-verifies against crates.io
each database entry that `origin/develop` lacks, then caches the pass. A branch repeats those requests
only when it or `origin/develop` changes, not on every build.

- **Clone without `origin/develop`**: The check fails until you fetch it.
- **Shallow CI checkout**: The check cannot resolve the trusted base and trusts recorded dates instead.
- **Full-history pre-commit job**: The check verifies against the trusted base.

`make cargo-update` records dates for each change it accepts. After a manual lockfile edit, run
`bash scripts/check-cargo-cooldown.sh --update-db` to reconcile the database, which also prunes entries no
tracked lock resolves. The dependency-update command separately re-verifies newly added dates against
crates.io. Routine pre-commit and full checks use the committed database offline.

The pre-commit hook and `make check-cargo-cooldown` cache successful full checks as
`.cargo-cooldown.json` in `CARGO_TARGET_DIR`. When no Cargo target directory is set, the hook uses
`target/` at the repository root and Make uses its `TARGET_DIR`. CI uses its configured Cargo target
directory so persistent runners retain the cache between jobs.

Changes to any checked lockfile, the policy, audits, database, check script, or the trusted base's database
and lockfiles invalidate the cache. Failed checks are not cached. Treat this file as local verification state.
Do not restore it from an untrusted source.

**Gate limits**: The cooldown reduces exposure to newly published malicious registry releases. It
does not establish that older releases are safe, sandbox build scripts, or vet Git and local path
dependencies. Development-tool bootstrap commands such as `make install-tools` install external
packages with separate dependency resolutions and stay outside this repository-lockfile gate.

Direct Cargo and Maturin invocations bypass Make. Editor integrations such as rust-analyzer can run
build scripts as soon as a lockfile changes. Before opening an untrusted branch in an editor, run
`make check-cargo-cooldown`. Pass `--locked` when building repository code directly, and keep manifests
and lockfiles unchanged between the check and compilation.

## Builds

The Python package and the standalone Nautilus CLI are separate build artifacts. `make build-debug` and
`make build` install the Python package into `python/.venv`. Neither command updates the `nautilus` binary in
Cargo's binary directory. See the
[Nautilus CLI developer guide](#nautilus-cli-developer-guide) when changing or using the CLI.

After changing Rust code used by the Python package, use a debug build for normal development. It
skips release optimization and LTO, which reduces build time and peak memory use:

```bash
make build-debug
```

Use `make build` when you need an optimized build. The release profile uses fat LTO and one code
generation unit, which increases peak memory use. Fat LTO can complete on a 16 GB machine when the
build has access to the full memory allocation and sufficient swap. Check VM or container memory
limits when applicable.

If the linker runs out of memory, use ThinLTO for an optimized local build:

```bash
CARGO_PROFILE_RELEASE_LTO=thin make build
```

This override applies only to that command. Use the default fat LTO profile for performance
measurements.

Profile the verification wheel build from `python/` after syncing development dependencies.

```bash
CARGO_BUILD_JOBS=8 uv run --no-sync maturin build --locked --profile ci-pr-wheel --timings
```

Cargo writes the timing report under `target/cargo-timings/` at the repository root by default.
Use a fresh target directory for a cold build and the same directory after an edit to measure rebuild time.

### Refresh after pulling changes

Use the command for the affected artifact. The build targets sync the locked development dependencies.
Python-only edits to an editable installation take effect the next time Python imports the files.
Run `uv lock --project python` after editing dependencies in `pyproject.toml`.

| Changed input                                      | Command              | Updated artifact                                     |
| -------------------------------------------------- | -------------------- | ---------------------------------------------------- |
| `python/pyproject.toml` or `python/uv.lock`        | `make sync`          | Development and test dependencies in `python/.venv`. |
| Rust code used by Python                           | `make build-debug`   | Editable Python package and debug extension.         |
| PyO3 bindings, wrapped Rust docs, or stub sources  | `make py-stubs`      | Generated Python type stubs and PyO3 docstrings.     |
| CLI code, SQL initialization code, or `schema/sql` | `make install-cli`   | Standalone `nautilus` binary in Cargo's bin path.    |
| Cargo, uv, `prek`, or OSV Scanner tool pins        | `make install-tools` | Pinned development tools.                            |

For a Python-only change after the editable build, run a focused test from the repository root
with `uv run --project python --no-sync pytest python/tests/unit/test_public_module_names.py`.

The environment variables in [Configure environment variables](#4-configure-environment-variables)
contain checkout-specific paths. After switching checkouts, changing the selected Python version,
or recreating `python/.venv`, activate that checkout's environment and export the variables again.
Verify that the shell resolves Python from the expected checkout:

```bash
source python/.venv/bin/activate
command -v python
python --version
```

In Fish, use `source python/.venv/bin/activate.fish` for activation. Activation alone does not refresh
`PYO3_PYTHON`. Repeat the environment variable commands above for the selected checkout.

## Faster builds

The Cranelift code generation backend can reduce local build time for development, tests, and IDE
checks. It requires the nightly Rust toolchain and local changes to `Cargo.toml`:

```bash
rustup toolchain install nightly --component rust-analyzer,rustc-codegen-cranelift
```

Save the patch below, then apply it with `git apply <patch>`. Remove it with
`git apply -R <patch>` before pushing changes.

:::warning
Do not commit these changes. The cranelift patch is for local development only and will break CI if pushed.
:::

```diff
diff --git a/Cargo.toml b/Cargo.toml
--- a/Cargo.toml
+++ b/Cargo.toml
@@ -1,3 +1,5 @@
+cargo-features = ["codegen-backend"]
+
 [workspace]
 resolver = "2"
 members = [
@@ -424,6 +426,7 @@
 lto = false
 panic = "unwind"
 incremental = true
+codegen-backend = "cranelift"

 # Compile third-party deps at opt-level=1 in dev/test profiles. Workspace
 # members keep opt-level=0 (fast iteration); deps recompile rarely so the
@@ -444,6 +447,7 @@
 strip = false
 lto = false
 incremental = true
+codegen-backend = "cranelift"

 [profile.test.package."*"]
 opt-level = 1
@@ -452,6 +456,7 @@
 inherits = "test"
 debug = false # Improves compile times
 strip = "debuginfo" # Improves compile times
+codegen-backend = "cranelift"

 [profile.ci-pr]
 inherits = "test"
```

Run local build commands with `RUSTUP_TOOLCHAIN=nightly`, for example:

```bash
RUSTUP_TOOLCHAIN=nightly make build-debug
```

Set the same toolchain in your [rust-analyzer settings](#rust-analyzer-settings) when using this
local patch.

## Services

The Compose file pins PostgreSQL 18, Redis, and pgAdmin images. Before starting PostgreSQL 18
with an existing volume from an earlier major version, back up the database and migrate it using
[dump/restore or `pg_upgrade`](https://www.postgresql.org/docs/18/upgrading.html). Changing the
image does not upgrade the stored data.

For Debian-to-Alpine migration, back up and dump/restore the database even when the PostgreSQL major
version is unchanged. The images use different libc collation rules, so reusing the old data directory
can invalidate indexes.

Initialize PostgreSQL, Redis, and pgAdmin from the repository root:

```bash
make init-services
```

This starts the containers and initializes the NautilusTrader database schema. To start the
containers without reinitializing the schema, run `make start-services`. To start one service, use
the Compose file directly:

```bash
docker compose -f .docker/docker-compose.yml up -d postgres
```

The development services are:

- `postgres`: PostgreSQL with `POSTGRES_USER=nautilus`, `POSTGRES_PASSWORD=pass`, and
  `POSTGRES_DB=nautilus` by default.
- `redis`: Redis server.
- `pgadmin`: pgAdmin 4 for database management and administration.

:::info
Please use this as development environment only. For production, use a proper and more secure setup.
:::

Use `make stop-services` to stop the containers without removing their data. Use
`make purge-services` only when you intend to delete the development volumes.

PostgreSQL-backed tests can each maintain several connections. On a high-core workstation, the
local nextest concurrency can exceed the development container's connection limit. Use the CI
profile to match CI's lower concurrency:

```bash
NEXTEST_PROFILE=ci make cargo-test-extras
```

To retain more local parallelism, set an explicit bounded worker count, for example:

```bash
NEXTEST_TEST_THREADS=8 make cargo-test-extras
```

The workspace Rust test target defaults to two Nautilus runtime workers per test process. Set
`NAUTILUS_WORKER_THREADS` to override this limit.

Local Make targets cap Cargo at 32 build jobs and Nextest at 64 test processes, subject to the
host's logical CPU count. Lower the Cargo job limit when other builds need memory headroom.

```bash
CARGO_BUILD_JOBS=16 make pre-flight
```

## Nautilus CLI developer guide

The Nautilus CLI is a standalone Rust binary for PostgreSQL administration and other repository
operations. It is independent from the Python package installed by `make build-debug` or `make build`.
The `nautilus-blockchain` binary provides block sync, DEX pool discovery, and pool analysis. See the
[blockchain command-line tool](../integrations/blockchain.md#command-line-tool).

### Build and select the CLI

Install the CLI from the current checkout with:

```bash
make install-cli
```

This target runs `cargo install --locked --force` and places `nautilus` in Cargo's binary directory,
normally `~/.cargo/bin`. Reinstall it after pulling changes to `crates/cli`, SQL initialization code,
or `schema/sql`. An installed CLI can otherwise remain older than the checkout while reading newer
schema files from it.

Before running repository-dependent commands, check which binary the shell resolves and its version:

```bash
command -v nautilus
nautilus --version
```

To build and run the CLI directly from the checkout without replacing the installed binary, use:

```bash
cargo run --locked --package nautilus-cli --bin nautilus -- --help
```

:::warning
On Linux systems with GNOME, `/usr/bin/nautilus` is normally the GNOME file manager. Select the
NautilusTrader CLI with one of these methods:

- Put `~/.cargo/bin` before `/usr/bin` in `PATH`.
- Run `~/.cargo/bin/nautilus` explicitly.
- Add `alias nautilus="$HOME/.cargo/bin/nautilus"` to the shell configuration.

:::

Windows source installs require GNU Make through MSYS2 or WSL. The nightly workflow also publishes
a Windows x86-64 CLI archive.

Run `nautilus --help` to view the available command groups.

### Database commands

The database commands accept connection settings as command-line arguments or through a `.env` file
in the current working directory or one of its parents. The CLI also accepts the corresponding
environment variables.

| Flag         | Environment variable | Purpose                                                       |
| ------------ | -------------------- | ------------------------------------------------------------- |
| `--host`     | `POSTGRES_HOST`      | Database host.                                                |
| `--port`     | `POSTGRES_PORT`      | Database port.                                                |
| `--username` | `POSTGRES_USERNAME`  | Connecting administrator (`nautilus` by default).             |
| `--password` | `POSTGRES_PASSWORD`  | Administrator password and password for the application role. |
| `--database` | `POSTGRES_DATABASE`  | Existing database and name of the role that `init` creates.   |
| `--schema`   | `SCHEMA_DIR`         | Directory containing the SQL schema files.                    |

For the default Compose service, use these settings. If your administrator role is `postgres`,
set `POSTGRES_USERNAME=postgres` instead.

```dotenv
POSTGRES_HOST=localhost
POSTGRES_PORT=5432
POSTGRES_USERNAME=nautilus
POSTGRES_PASSWORD=pass
POSTGRES_DATABASE=nautilus
```

`nautilus database init` creates or updates the roles and schema from the SQL files. Pass the schema
directory explicitly so renamed clones and worktrees do not depend on checkout path detection:

```bash
nautilus database init --schema "$PWD/schema/sql"
```

Use a CLI built from the same checkout as these schema files. The initialization is designed to be
re-run, including after an earlier run stopped partway through.

`nautilus database assign-account` assigns account events persisted before trader-scoped caching to
a trader. A Postgres cache refuses to connect while such events exist, so run it for each account
listed in that error:

```bash
nautilus database assign-account --account-id SIM-001 --trader-id TRADER-001
```

:::danger
`nautilus database drop` removes the target schema, privileges, role, and stored data. Use it only
for a disposable database or after confirming that the data can be deleted.
:::

Run `nautilus database --help` for the complete command syntax.

## Python editor settings

The repository does not ship shared editor settings; `.gitignore` excludes `.vscode/`, so each
contributor keeps their own. For VS Code, install the
[Ruff](https://marketplace.visualstudio.com/items?itemName=charliermarsh.ruff) and
[Python](https://marketplace.visualstudio.com/items?itemName=ms-python.python) (with Pylance)
extensions. [Tombi](https://marketplace.visualstudio.com/items?itemName=tombi-toml.tombi) is optional
and formats TOML with the repository's `tombi.toml`, like the pre-commit hook. For Rust, see
[Rust analyzer settings](#rust-analyzer-settings).

Add these settings to the workspace `.vscode/settings.json`:

```json tab="VSCode"
{
    "python.defaultInterpreterPath": "${workspaceFolder}/python/.venv/bin/python",
    "ruff.importStrategy": "fromEnvironment",
    "ruff.configuration": "${workspaceFolder}/python/pyproject.toml",
    "python.analysis.extraPaths": [
        "${workspaceFolder}/docs/tutorials"
    ],
    "[python]": {
        "editor.defaultFormatter": "charliermarsh.ruff",
        "editor.formatOnSave": true
    }
}
```

- `python.defaultInterpreterPath` points to the uv-managed environment at `python/.venv`. On Windows,
  use `${workspaceFolder}/python/.venv/Scripts/python.exe`. VS Code reads this setting only until an
  interpreter is selected for the workspace, so in an existing workspace run
  **Python: Select Interpreter** once and choose `python/.venv`.
- `ruff.importStrategy` makes the extension use the Ruff version pinned in `python/.venv` instead of
  its bundled version, which may lint and format differently.
- `ruff.configuration` points to the Ruff configuration in `python/pyproject.toml`. There is no Ruff
  configuration at the repository root, so without this setting the extension falls back to Ruff
  defaults and reports false import-sorting (`I001`) errors.
- `python.analysis.extraPaths` lets Pylance resolve the tutorial strategy imports, such as
  `ema_cross`, that examples load from `docs/tutorials` by changing `sys.path` at runtime. Add other
  directories that examples insert into `sys.path` the same way.

:::note
Format-on-save is close to the project style but not identical. `make format` also runs
`scripts/format-python.py --fix` and `cargo +nightly fmt`, and the pre-commit hooks run further
Python formatters, so `make format` and `make pre-commit` remain the source of truth. VS Code skips
format-on-save when `files.autoSave` is `afterDelay`.
:::

## Rust analyzer settings

Rust analyzer is a popular language server for Rust and integrates with many IDEs. Configure its
`VIRTUAL_ENV` to use `python/.venv`. If PyO3 analysis cannot locate Python, also provide the
`PYO3_PYTHON` and `PYTHONHOME` values from [Configure environment variables](#4-configure-environment-variables).
The examples below cover VS Code and AstroNvim. For other settings, see the
[rust-analyzer configuration](https://rust-analyzer.github.io/book/configuration.html).

```json tab="VSCode"
{
    "rust-analyzer.restartServerOnConfigChange": true,
    "rust-analyzer.linkedProjects": [
        "Cargo.toml"
    ],
    "rust-analyzer.cargo.features": "all",
    "rust-analyzer.check.workspace": false,
    "rust-analyzer.check.extraEnv": {
        "VIRTUAL_ENV": "<path-to-nautilus-trader>/python/.venv",
        "CC": "clang",
        "CXX": "clang++"
    },
    "rust-analyzer.cargo.extraEnv": {
        "VIRTUAL_ENV": "<path-to-nautilus-trader>/python/.venv",
        "CC": "clang",
        "CXX": "clang++"
    },
    "rust-analyzer.runnables.extraEnv": {
        "VIRTUAL_ENV": "<path-to-nautilus-trader>/python/.venv",
        "CC": "clang",
        "CXX": "clang++"
    },
    "rust-analyzer.check.features": "all",
    "rust-analyzer.testExplorer": true
}
```

```lua tab="Neovim (AstroLSP)"
config = {
  rust_analyzer = {
    settings = {
      ["rust-analyzer"] = {
        restartServerOnConfigChange = true,
        linkedProjects = { "Cargo.toml" },
        cargo = {
          features = "all",
          extraEnv = {
            VIRTUAL_ENV = "<path-to-nautilus-trader>/python/.venv",
            CC = "clang",
            CXX = "clang++",
          },
        },
        check = {
          workspace = false,
          command = "check",
          features = "all",
          extraEnv = {
            VIRTUAL_ENV = "<path-to-nautilus-trader>/python/.venv",
            CC = "clang",
            CXX = "clang++",
          },
        },
        runnables = {
          extraEnv = {
            VIRTUAL_ENV = "<path-to-nautilus-trader>/python/.venv",
            CC = "clang",
            CXX = "clang++",
          },
        },
        testExplorer = true,
      },
    },
  },
}
```
