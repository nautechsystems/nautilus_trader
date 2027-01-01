# Variables
PROJECT?=nautechsystems/nautilus_trader
REGISTRY?=ghcr.io/
IMAGE?=$(REGISTRY)$(PROJECT)
GIT_TAG:=$(shell git rev-parse --abbrev-ref HEAD)
IMAGE_FULL?=$(IMAGE):$(GIT_TAG)

# Shared and NautilusTrader-specific Cargo tool versions
CARGO_AUDIT_VERSION = $(shell bash scripts/cargo-tool-version.sh cargo-audit)
CARGO_BINSTALL_VERSION = $(shell bash scripts/cargo-tool-version.sh cargo-binstall)
CARGO_CODSPEED_VERSION = $(shell bash scripts/cargo-tool-version.sh cargo-codspeed)
CARGO_DENY_VERSION = $(shell bash scripts/cargo-tool-version.sh cargo-deny)
CARGO_EDIT_VERSION = $(shell bash scripts/cargo-tool-version.sh cargo-edit)
CARGO_FUZZ_VERSION = $(shell bash scripts/cargo-tool-version.sh cargo-fuzz)
CARGO_HAWK_VERSION = $(shell bash scripts/cargo-tool-version.sh cargo-hawk)
CARGO_LLVM_COV_VERSION = $(shell bash scripts/cargo-tool-version.sh cargo-llvm-cov)
CARGO_MACHETE_VERSION = $(shell bash scripts/cargo-tool-version.sh cargo-machete)
CARGO_NEXTEST_VERSION = $(shell bash scripts/cargo-tool-version.sh cargo-nextest)
CARGO_VET_VERSION = $(shell bash scripts/cargo-tool-version.sh cargo-vet)
RUST_CODE_ANALYSIS_VERSION = $(shell bash scripts/cargo-tool-version.sh rust-code-analysis-cli)
CBINDGEN_VERSION = $(shell bash scripts/cargo-tool-version.sh cbindgen)
FLAMEGRAPH_VERSION = $(shell bash scripts/cargo-tool-version.sh flamegraph)
LYCHEE_VERSION = $(shell bash scripts/cargo-tool-version.sh lychee)

# Shared and NautilusTrader-specific tool versions
PREK_VERSION = $(shell bash scripts/tool-version.sh prek)
NIGHTLY_TOOLCHAIN = $(shell bash scripts/tool-version.sh miri)
DOCSRS_TOOLCHAIN = $(shell bash scripts/tool-version.sh nightly)
SOCKET_CLI_VERSION = $(shell bash scripts/tool-version.sh socket-cli)
TOKEI_VERSION = $(shell bash scripts/tool-version.sh tokei)
UV_VERSION = $(shell bash scripts/uv-version.sh)
UV_REQUIRED_SPEC := $(shell awk -F'"' '\
	/^\[tool\.uv\]/ { in_section=1; next } \
	/^\[/ { in_section=0 } \
	in_section && /^[[:space:]]*required-version[[:space:]]*=/ { print $$2; exit } \
' python/pyproject.toml)

V = 0  # 0 / 1 - verbose mode
Q = $(if $(filter 1,$V),,@) # Quiet mode, suppress command output
M = $(shell printf "\033[0;34m>\033[0m") # Message prefix for commands
empty :=
space := $(empty) $(empty)
comma := ,

# Nextest shows failures and the final summary unless verbose output is requested
NEXTEST_VERBOSE ?= false
ifeq ($(NEXTEST_VERBOSE),true)
NEXTEST_OUTPUT_ARGS := --verbose
else
NEXTEST_OUTPUT_ARGS := --status-level fail --final-status-level flaky
endif

TEST_ENV := bash "$(CURDIR)/scripts/strip-adapter-env.bash"

# Set UV_SYNC_FLAGS= on standalone make sync to prune packages outside its groups
UV_SYNC_FLAGS ?= --inexact

# TARGET_DIR controls where Cargo places build artifacts
TARGET_DIR ?= $(CURDIR)/target

# Compiler configuration
# CC and CXX are left to the caller's environment: C build scripts rerun when
# they change, so exporting them here would rebuild most of the workspace
# whenever a plain cargo command (such as a git hook) runs between make targets.
# When sccache is available, wraps rustc for build caching.
# Set CARGO_INCREMENTAL=0 with sccache for better cache hit rates.
# To disable sccache: make build SCCACHE=
SCCACHE ?= $(shell command -v sccache 2>/dev/null)

ifneq ($(SCCACHE),)
RUSTC_WRAPPER ?= sccache
CARGO_INCREMENTAL ?= 0
export RUSTC_WRAPPER
export CARGO_INCREMENTAL
endif

# FAIL_FAST controls whether `cargo nextest` should stop after the first test
# failure. When set to `true` the `--no-fail-fast` flag is omitted so tests
# abort on the first failure. When `false` (the default) the flag is included
# allowing the full test suite to run.
FAIL_FAST ?= false

# NEXTEST_PROFILE selects the nextest profile from .config/nextest.toml.
# CI should set NEXTEST_PROFILE=ci to limit parallelism on resource-constrained runners.
NEXTEST_PROFILE ?= default

# Local Rust concurrency defaults are capped by host CPU count so lower-spec
# machines do not inherit settings meant for high-core workstations.
# Override with CARGO_BUILD_JOBS or NEXTEST_TEST_THREADS when needed
HOST_OS := $(shell uname -s)
HOST_CPU_COUNT := $(shell \
	n=`getconf _NPROCESSORS_ONLN 2>/dev/null` || n=; \
	if [ -z "$$n" ]; then n=`sysctl -n hw.ncpu 2>/dev/null` || n=; fi; \
	if [ -z "$$n" ]; then n="$${NUMBER_OF_PROCESSORS:-1}"; fi; \
	n=`printf '%s' "$$n" | tr -cd '0-9'`; \
	if [ -z "$$n" ]; then n=1; fi; \
	printf '%s' "$$n")

ifeq ($(CI),true)
LOCAL_CARGO_BUILD_JOBS_DEFAULT :=
LOCAL_NEXTEST_TEST_THREADS_DEFAULT :=
else
LOCAL_CARGO_BUILD_JOBS_DEFAULT := $(shell \
	n='$(HOST_CPU_COUNT)'; \
	[ "$$n" -gt 32 ] && n=32; \
	printf '%s' "$$n")
ifeq ($(NEXTEST_PROFILE),ci)
LOCAL_NEXTEST_TEST_THREADS_DEFAULT :=
else
LOCAL_NEXTEST_TEST_THREADS_DEFAULT := $(shell \
	n='$(HOST_CPU_COUNT)'; \
	[ "$$n" -gt 64 ] && n=64; \
	printf '%s' "$$n")
endif
endif

ifeq ($(origin CARGO_BUILD_JOBS),undefined)
CARGO_BUILD_JOBS_FOR_RUST := $(LOCAL_CARGO_BUILD_JOBS_DEFAULT)
else
CARGO_BUILD_JOBS_FOR_RUST := $(CARGO_BUILD_JOBS)
endif

ifeq ($(origin NEXTEST_TEST_THREADS),undefined)
NEXTEST_TEST_THREADS_FOR_RUST := $(LOCAL_NEXTEST_TEST_THREADS_DEFAULT)
else
NEXTEST_TEST_THREADS_FOR_RUST := $(NEXTEST_TEST_THREADS)
endif

# Doctests run under the libtest harness rather than nextest, so the same local
# concurrency cap is passed through as a harness argument.
ifneq ($(strip $(NEXTEST_TEST_THREADS_FOR_RUST)),)
DOCTEST_HARNESS_ARGS := -- --test-threads=$(NEXTEST_TEST_THREADS_FOR_RUST)
else
DOCTEST_HARNESS_ARGS :=
endif

# CARGO_CI_PROFILE selects the Cargo profile shared by Rust tests, stub generation,
# and debug Python builds.
CARGO_CI_PROFILE ?= nextest

PYTHON_EXTENSION_PATH := $(firstword $(wildcard \
	python/nautilus_trader/_libnautilus*.so \
	python/nautilus_trader/_libnautilus*.pyd))
PY_STUB_STAMP := $(TARGET_DIR)/.py-stubs.stamp
# Track input paths separately so additions and deletions also invalidate the stamp.
PY_STUB_INPUT_LIST := $(TARGET_DIR)/.py-stubs.inputs
PY_STUB_INPUT_LIST_COMMAND = { \
	printf '%s\n' .cargo/config.toml Cargo.lock Cargo.toml Makefile rust-toolchain.toml \
		python/generate_docstrings.py python/generate_stubs.py python/pyproject.toml python/uv.lock; \
	find crates -type f \( -name '*.rs' -o -name Cargo.toml \); \
	find python/nautilus_trader -type f \( -name '*.py' -o -name '*.pyi' \); \
}
# Collect stub prerequisites only when Make can reach the stamp
ifneq ($(filter $(abspath py-stubs $(PY_STUB_STAMP)),$(abspath $(MAKECMDGOALS))),)
PY_STUB_INPUTS := $(shell $(PY_STUB_INPUT_LIST_COMMAND))
endif

# Select the appropriate flag for `cargo nextest` depending on FAIL_FAST.
ifeq ($(FAIL_FAST),true)
FAIL_FAST_FLAG :=
else
FAIL_FAST_FLAG := --no-fail-fast
endif

# EXTRA_FEATURES allows adding optional features to cargo builds/tests.
# Can be set directly: make cargo-test EXTRA_FEATURES="hypersync,nautilus-common/sbe"
# Or use convenience flags below for backwards compatibility.
EXTRA_FEATURES ?=

# HYPERSYNC is a convenience flag that adds hypersync to EXTRA_FEATURES.
# Can be overridden: make check-code HYPERSYNC=true
HYPERSYNC ?= false
ifeq ($(HYPERSYNC),true)
EXTRA_FEATURES += hypersync
endif

# DEFI controls whether defi feature is included (default: true).
# Can be disabled: make cargo-test-core DEFI=false
DEFI ?= true
ifeq ($(DEFI),true)
BASE_FEATURES := $(shell bash scripts/cargo-features.bash)
else
BASE_FEATURES := $(shell bash scripts/cargo-features.bash --no-defi)
endif

# $(shell) swallows a failing or missing script, and an empty list silently
# compiles every Rust gate with no features rather than failing.
ifeq ($(strip $(BASE_FEATURES)),)
$(error scripts/cargo-features.bash produced no features)
endif

# Combine base features with extra features
ifneq ($(strip $(EXTRA_FEATURES)),)
CARGO_FEATURES := $(BASE_FEATURES),$(EXTRA_FEATURES)
else
CARGO_FEATURES := $(BASE_FEATURES)
endif
CORE_SELECTED_FEATURE_LIST := $(filter-out hypersync,$(subst $(comma),$(space),$(CARGO_FEATURES)))
CORE_SELECTED_FEATURES := $(subst $(space),$(comma),$(strip $(CORE_SELECTED_FEATURE_LIST))),nautilus-serialization/sbe,nautilus-infrastructure/postgres

# Standard-precision (64-bit) selection, shared by the test and clippy targets.
# Two independent routes re-enable high precision, and both must be closed or the build
# silently runs high precision under a standard-precision name:
#   --no-default-features       most adapters declare default = [..., "high-precision"]
#   --exclude nautilus-blockchain   it depends on nautilus-model/defi, which implies high-precision
# `cargo tree` does not reflect either route reliably here. Verify a change by deleting an
# `#[allow(clippy::useless_conversion)]` in crates/model/src/types/quantity.rs and confirming
# clippy reports it under this selection.
STANDARD_PRECISION_ARGS := --workspace --exclude nautilus-blockchain --no-default-features --lib --tests --features "ffi,python"
SIM_PACKAGES := -p nautilus-common -p nautilus-core -p nautilus-event-store \
	-p nautilus-network -p nautilus-execution -p nautilus-live -p nautilus-aperiodic -p nautilus-gridnews
SIM_ADAPTER_PACKAGES := -p nautilus-okx -p nautilus-coinapi -p nautilus-derive -p nautilus-finfeed -p nautilus-kalshi -p nautilus-lighter
SIM_MODULE_FILTER := test(dst::)
SIM_ADAPTER_FILTERSET := $(SIM_MODULE_FILTER) + package(nautilus-finfeed) + package(nautilus-kalshi)
SIM_FILTERSET := package(nautilus-common) + package(nautilus-event-store) + \
	package(nautilus-network) + \
	package(nautilus-execution) + \
	package(nautilus-aperiodic) + \
	package(nautilus-gridnews) + \
	(package(nautilus-live) & test(test_startup_reconciliation_times_out_waiting_for_mass_status)) + \
	(package(nautilus-live) & $(SIM_MODULE_FILTER)) + \
	(package(nautilus-live) & test(~task::tests)) + \
	(package(nautilus-live) & test(test_bulk_report_acceptance)) + \
	(package(nautilus-live) & test(test_position_report_acceptance)) + \
	(package(nautilus-live) & (test(test_targeted_report_acceptance) | test(test_targeted_collection))) + \
	(package(nautilus-core) & test(~virtual_time))
SIM_HIGH_PRECISION_PACKAGES := -p nautilus-common -p nautilus-execution

# RUSTFLAGS replaces Cargo's configured target flags, including -Dwarnings.
# Keep the simulation cfg and warning policy when the caller supplies RUSTFLAGS.
SIM_RUSTFLAGS := --cfg madsim -Dwarnings

CARGO_BUILD_JOB_TARGETS := install install-debug build build-debug build-wheel py-stubs check-code \
	check-code-sim check-code-standard-precision \
	check-all-targets clippy clippy-fix clippy-fix-nightly clippy-pedantic-crate-% \
	clippy-strict-audit \
	docs docs-rust check-docsrs cargo-build cargo-check check-features check-features-defi \
	hawk cargo-test \
	cargo-test-extras cargo-test-postgres-ci cargo-test-doc cargo-test-core-local cargo-test-core-selected \
	cargo-test-core cargo-test-adapters cargo-test-sim cargo-test-core-debug \
	cargo-test-core-local-debug cargo-test-lib cargo-test-standard-precision \
	cargo-test-debug cargo-test-coverage cargo-test-crate-% \
	cargo-test-coverage-crate-% cargo-test-coverage-html \
	cargo-test-coverage-crate-html-% cargo-miri-core cargo-miri-model \
	cargo-miri-plugin cargo-miri-core-ffi cargo-miri cargo-ci-benches cargo-codspeed-build \
	install-cli

# Apple ld can emit compact-unwind size warnings for large Rust binaries
# Rust source warnings remain denied by -Dwarnings in .cargo/config.toml
ifeq ($(HOST_OS),Darwin)
ifeq ($(origin CARGO_BUILD_WARNINGS),undefined)
$(CARGO_BUILD_JOB_TARGETS): export CARGO_BUILD_WARNINGS=warn
endif
endif

NEXTEST_ENV_TARGETS := cargo-test cargo-test-extras cargo-test-postgres-ci cargo-test-core-local \
	cargo-test-core-selected cargo-test-core cargo-test-adapters cargo-test-sim cargo-test-core-debug \
	cargo-test-core-local-debug cargo-test-lib cargo-test-standard-precision \
	cargo-test-debug cargo-test-coverage cargo-test-crate-% \
	cargo-test-coverage-crate-% cargo-test-coverage-html \
	cargo-test-coverage-crate-html-% cargo-miri-core cargo-miri-model \
	cargo-miri-plugin cargo-miri

ifneq ($(strip $(CARGO_BUILD_JOBS_FOR_RUST)),)
$(CARGO_BUILD_JOB_TARGETS): export CARGO_BUILD_JOBS=$(CARGO_BUILD_JOBS_FOR_RUST)
ifeq ($(origin CARGO_BUILD_JOBS),undefined)
check-features check-features-defi: export CARGO_BUILD_JOBS := $(shell \
	n='$(CARGO_BUILD_JOBS_FOR_RUST)'; \
	[ "$$n" -gt 16 ] && n=16; \
	printf '%s' "$$n")
endif
endif

ifneq ($(strip $(NEXTEST_TEST_THREADS_FOR_RUST)),)
$(NEXTEST_ENV_TARGETS): export NEXTEST_TEST_THREADS=$(NEXTEST_TEST_THREADS_FOR_RUST)
endif

# Core crates (excludes adapters/* and workspace members without tests)
CORE_CRATES := nautilus-analysis nautilus-backtest nautilus-common nautilus-core \
    nautilus-cryptography nautilus-data nautilus-event-store nautilus-execution \
    nautilus-indicators nautilus-infrastructure nautilus-live nautilus-model \
    nautilus-network nautilus-persistence nautilus-macros \
    nautilus-plugin nautilus-portfolio nautilus-risk nautilus-serialization \
    nautilus-system nautilus-testkit nautilus-trading

# Crates tested in the workspace-compiled adapter lane
ADAPTER_CRATES := nautilus-aperiodic nautilus-architect-ax nautilus-betfair nautilus-binance \
    nautilus-blockchain nautilus-bybit nautilus-cli \
    nautilus-coinapi nautilus-coinbase nautilus-databento nautilus-deribit nautilus-derive \
    nautilus-dydx nautilus-finfeed nautilus-gridnews nautilus-hyperliquid \
    nautilus-interactive-brokers nautilus-kalshi nautilus-kraken nautilus-lighter \
    nautilus-okx nautilus-polymarket nautilus-pyo3 \
    nautilus-pyo3-stubgen nautilus-sandbox nautilus-tardis pyo3-stub-gen pyo3-stub-gen-derive

# Workspace members without Rust test functions:
# nautilus-trader is the container library, and nautilus-tutorials has a binary
# target with test = false.
NO_TEST_CRATES := nautilus-trader nautilus-tutorials

# > Colors
# Use ANSI escape codes directly for cross-platform compatibility (Git Bash on Windows doesn't have tput)
RED    := \033[0;31m
GREEN  := \033[0;32m
YELLOW := \033[0;33m
BLUE   := \033[0;34m
PURPLE := \033[0;35m
CYAN   := \033[0;36m
GRAY   := \033[0;37m
RESET  := \033[0m

checking = @printf "$(BLUE)> Checking %s$(RESET)\n" "$(1)"

.DEFAULT_GOAL := help

# Requires GNU Make across all platforms (Windows users should install it via MSYS2 or WSL).

#== Installation

.PHONY: sync sync-python-dev sync-python-docs
PYTHON_ADDITIVE_SYNCS := sync-python-dev sync-python-docs
ifneq ($(filter pytest-collect-fast pytest-isolated,$(MAKECMDGOALS)),)
PYTHON_ADDITIVE_SYNCS += sync
endif
$(PYTHON_ADDITIVE_SYNCS): override UV_SYNC_FLAGS := $(strip $(filter-out --inexact,$(UV_SYNC_FLAGS)) --inexact)

sync: PYTHON_SYNC_GROUPS := --group dev --group test --extra visualization
sync:  #-- Sync Python development and test dependencies
sync-python-dev: PYTHON_SYNC_GROUPS := --group dev
sync-python-docs: PYTHON_SYNC_GROUPS := --group docs
sync-python-docs:  #-- Sync Python documentation dependencies
sync sync-python-dev sync-python-docs:
	@if [ -z "$(UV_REQUIRED_SPEC)" ]; then \
		printf "$(RED)ERROR: Could not find required-version in python/pyproject.toml$(RESET)\n"; \
		exit 1; \
	fi
	@found="$$(uv --version 2>/dev/null | awk '{print $$2}' || true)"; \
	if [ -z "$$found" ]; then \
		printf "$(RED)ERROR: uv not found, $(UV_REQUIRED_SPEC) required; run \`make install-uv\` to install $(UV_VERSION).$(RESET)\n"; \
		exit 1; \
	fi
	$(call checking,Python dependencies)
	$Q cd python && VIRTUAL_ENV= uv sync --locked $(PYTHON_SYNC_GROUPS) --no-install-project $(UV_SYNC_FLAGS)

.PHONY: install
install: check-cargo-cooldown build  #-- Install the package in release mode

.PHONY: install-debug
install-debug: check-cargo-cooldown build-debug  #-- Install the package in debug mode

#== Build

PYTHON_DEBUG_CHECK_GOALS := pytest pytest-doctest pytest-memray ty
PYTHON_EDITABLE_BUILDS := $(filter install install-debug build build-debug,$(MAKECMDGOALS)) \
	$(if $(filter $(PYTHON_DEBUG_CHECK_GOALS),$(MAKECMDGOALS)),build-debug)

# Share the dependency sync across combined build and check goals
ifneq ($(filter sync $(PYTHON_DEBUG_CHECK_GOALS) pytest-isolated \
	$(if $(strip $(PYTHON_EXTENSION_PATH) $(PYTHON_EDITABLE_BUILDS)),pytest-collect-fast),$(MAKECMDGOALS)),)
PYTHON_BUILD_SYNC := sync
else
PYTHON_BUILD_SYNC := sync-python-dev
endif

.PHONY: build
build: check-cargo-cooldown check-package-version $(PYTHON_BUILD_SYNC)  #-- Build and install the package in release mode
	$(info $(M) Building the Python extension in release mode...)
	$Q cd python && VIRTUAL_ENV= CARGO_TARGET_DIR="$(TARGET_DIR)" uv run --no-sync maturin develop --release --locked

.PHONY: build-debug
build-debug: check-cargo-cooldown check-package-version $(PYTHON_BUILD_SYNC)  #-- Build and install the package in debug mode
	$(call checking,Python debug build)
	$Q cd python && VIRTUAL_ENV= CARGO_TARGET_DIR="$(TARGET_DIR)" uv run --no-sync maturin develop --profile $(CARGO_CI_PROFILE) --locked

.PHONY: build-wheel
build-wheel: check-cargo-cooldown check-package-version $(PYTHON_BUILD_SYNC)  #-- Build a wheel distribution in release mode
	$(info $(M) Building the Python wheel in release mode...)
	$Q cd python && VIRTUAL_ENV= CARGO_TARGET_DIR="$(TARGET_DIR)" uv run --no-sync maturin build --release --locked --out ../dist

ifneq ($(filter py-stubs,$(MAKECMDGOALS)),)
build build-debug build-wheel: py-stubs
endif

.PHONY: py-stub-input-list-force
py-stub-input-list-force:

$(PY_STUB_INPUT_LIST): py-stub-input-list-force
	$Q mkdir -p "$(dir $(PY_STUB_INPUT_LIST))"
	$Q py_stub_input_tmp="$(PY_STUB_INPUT_LIST).$$$$"; \
	$(PY_STUB_INPUT_LIST_COMMAND) | LC_ALL=C sort > "$$py_stub_input_tmp"; \
	if ! cmp -s "$$py_stub_input_tmp" "$(PY_STUB_INPUT_LIST)"; then \
		mv "$$py_stub_input_tmp" "$(PY_STUB_INPUT_LIST)"; \
	else \
		rm "$$py_stub_input_tmp"; \
	fi

$(PY_STUB_STAMP): $(PY_STUB_INPUTS) $(PY_STUB_INPUT_LIST) | check-cargo-cooldown $(PYTHON_BUILD_SYNC)
	$(call checking,Python stub generation)
	$Q mkdir -p "$(dir $(PY_STUB_STAMP))"
	$Q cd python && VIRTUAL_ENV= NAUTILUS_STUB_PROFILE=$(CARGO_CI_PROFILE) \
		CARGO_TARGET_DIR="$(TARGET_DIR)" uv run --no-sync python generate_stubs.py
	$Q touch "$(PY_STUB_STAMP)"

.PHONY: py-stubs
py-stubs: check-cargo-cooldown $(PY_STUB_STAMP)  #-- Regenerate Python type stubs when their inputs change

.PHONY: check-package-version
check-package-version:
	$Q bash scripts/package-version.sh --check >/dev/null

.PHONY: check-generated-drift
check-generated-drift:  #-- Check generated stubs and docstrings are committed
	$(call checking,generated stubs and docstrings)
	$Q bash scripts/ci/check-generated-drift.bash

#== Clean

.PHONY: clean
clean: clean-build-artifacts clean-caches clean-builds  #-- Clean all build artifacts, caches, and builds

.PHONY: ib-stop
ib-stop:  #-- Stop local TWS/IBC processes and Docker IB Gateway containers
	@echo "Stopping local TWS/IBC processes..."
	@pkill -TERM -f "Trader Workstation" || true
	@pkill -TERM -f "ibcstart.sh" || true
	@pkill -TERM -f "displaybannerandlaunch.sh" || true
	@echo "Stopping Docker IB Gateway containers..."
	@docker ps --format '{{.Names}} {{.Image}}' | awk '/ib-gateway|ibgateway|Trader Workstation|tws/ {print $$1}' | xargs -r docker stop >/dev/null 2>&1 || true
	@sleep 2
	@pkill -KILL -f "Trader Workstation" || true
	@pkill -KILL -f "ibcstart.sh" || true
	@pkill -KILL -f "displaybannerandlaunch.sh" || true
	@docker ps --format '{{.Names}} {{.Image}}' | awk '/ib-gateway|ibgateway|Trader Workstation|tws/ {print $$1}' | xargs -r docker kill >/dev/null 2>&1 || true
	@echo "Done."

.PHONY: clean-builds
clean-builds:  #-- Clean distribution and target directories
	$Q rm -rf dist target \
		crates/adapters/derive/fuzz/target \
		crates/adapters/lighter/fuzz/target \
		crates/adapters/lighter/fuzz/pornin/target \
		2>/dev/null || true

.PHONY: clean-build-artifacts
clean-build-artifacts:  #-- Clean compiled artifacts (.so, .dll, and .pyc files)
	@echo "Cleaning build artifacts..."
	# Clean Rust build artifacts (keep final libraries)
	find target -name "*.rlib" -delete 2>/dev/null || true
	find target -name "*.rmeta" -delete 2>/dev/null || true
	rm -rf target/*/build target/*/deps 2>/dev/null || true
	# Clean Python build artifacts
	find . -type d -name "__pycache__" -not -path "*/.venv*" -exec rm -rf {} + 2>/dev/null || true
	find . -type f -a \( -name "*.pyc" -o -name "*.pyo" \) -not -path "*/.venv*" -exec rm -f {} + 2>/dev/null || true
	find . -type f -a \( -name "*.so" -o -name "*.dll" -o -name "*.dylib" \) -not -path "*/.venv*" -exec rm -f {} + 2>/dev/null || true
	rm -rf build/ 2>/dev/null || true
	# Clean test artifacts
	rm -rf .coverage .benchmarks 2>/dev/null || true

.PHONY: clean-caches
clean-caches:  #-- Clean pytest, ruff, uv, and cargo caches
	rm -rf .pytest_cache .ruff_cache python/.pytest_cache python/.ruff_cache 2>/dev/null || true
	-uv cache prune --force
	-cargo clean --workspace

.PHONY: distclean
distclean: clean  #-- Nuclear clean - remove all untracked files (requires FORCE=1)
	@if [ "$$FORCE" != "1" ]; then \
		echo "Pass FORCE=1 to really nuke"; \
		exit 1; \
	fi
	@echo "WARNING: removing all untracked files (git clean -fxd)..."
	git clean -fxd -e test_data/large/ -e test_data/local/ -e python/.venv/

#== Code Quality

.PHONY: format
format:  #-- Format Rust (with nightly) and Python code
	$(call checking,Rust formatting)
	cargo +nightly fmt
	$(call checking,Python formatting)
	VIRTUAL_ENV= uv run --project python --no-sync ruff format . --config python/pyproject.toml --force-exclude
	$(call checking,Python statement formatting)
	VIRTUAL_ENV= uv run --project python --no-sync python scripts/format-python.py --fix .

.PHONY: pre-commit
pre-commit: check-cargo-cooldown  #-- Run all pre-commit hooks on all files
	@$(timer_start) prek run --all-files \
	$(call timer_end,Pre-commit)

ruff_check = VIRTUAL_ENV= uv run --project python --no-sync ruff check . --config python/pyproject.toml --fix --force-exclude

# The check-code target uses CARGO_FEATURES which is controlled by the HYPERSYNC flag.
# By default, hypersync is excluded to speed up checks. Override with: make check-code HYPERSYNC=true
.PHONY: check-code
check-code: check-cargo-cooldown  #-- Run clippy on lib/test targets and ruff --fix (use HYPERSYNC=true to include hypersync feature)
	$(info $(M) Running code quality checks...)
	@cargo clippy --locked --workspace --lib --tests --features "$(CARGO_FEATURES)" --profile nextest -- -D warnings
	@$(ruff_check)
	@printf "$(GREEN)Checks passed$(RESET)\n"

.PHONY: check-code-standard-precision
check-code-standard-precision: check-cargo-cooldown  #-- Run clippy on lib/test targets with standard precision
	$(info $(M) Running standard-precision code quality checks...)
	@cargo clippy --locked $(STANDARD_PRECISION_ARGS) --profile nextest -- -D warnings
	@printf "$(GREEN)Standard-precision checks passed$(RESET)\n"

.PHONY: check-code-sim
check-code-sim: export RUSTFLAGS := $(SIM_RUSTFLAGS) $(RUSTFLAGS)
check-code-sim: check-cargo-cooldown  #-- Run clippy on DST simulation lib/test targets
	$(call checking,Rust DST lints)
	@cargo clippy --locked $(SIM_PACKAGES) --lib --tests --features simulation --profile nextest -- -D warnings
	$(call checking,Rust adapter DST lints)
	@cargo clippy --locked $(SIM_ADAPTER_PACKAGES) --lib --tests --no-default-features --features simulation --profile nextest -- -D warnings
	@printf "$(GREEN)DST simulation checks passed$(RESET)\n"

.PHONY: check-all-targets
check-all-targets: check-cargo-cooldown  #-- Run clippy on all targets including bins and examples (nightly)
	$(call checking,Rust lints on all targets ($(or $(filter-out host-tuple,$(CARGO_BUILD_TARGET)),host)))
	@cargo clippy --locked --workspace --all-targets --features "$(CARGO_FEATURES),examples" --profile nextest -- -D warnings
	@printf "$(GREEN)All-targets check passed$(RESET)\n"

.PHONY: check-all-targets-macos
check-all-targets-macos:  #-- Check all Rust targets for macOS (Linux requires MACOS_SDKROOT)
ifeq ($(HOST_OS),Darwin)
	@$(MAKE) --no-print-directory check-all-targets \
		CARGO_BUILD_TARGET=host-tuple CARGO_TARGET_DIR="$(TARGET_DIR)/macos"
else ifeq ($(HOST_OS),Linux)
ifneq ($(strip $(MACOS_SDKROOT)),)
	@if [ ! -d "$$MACOS_SDKROOT" ]; then \
		printf 'macOS SDK directory not found: %s\n' "$$MACOS_SDKROOT" >&2; \
		exit 1; \
	fi
	@CC_aarch64_apple_darwin="$${CC_aarch64_apple_darwin:-clang}" \
		CXX_aarch64_apple_darwin="$${CXX_aarch64_apple_darwin:-clang++}" \
		AR_aarch64_apple_darwin="$${AR_aarch64_apple_darwin:-llvm-ar}" \
		$(MAKE) --no-print-directory check-all-targets \
		CARGO_BUILD_TARGET=aarch64-apple-darwin CARGO_TARGET_DIR="$(TARGET_DIR)/macos" \
		PYO3_CROSS_PYTHON_VERSION=3.13 SDKROOT="$$MACOS_SDKROOT"
else
	@printf '%s\n' 'Skipping macOS all-targets check. Set MACOS_SDKROOT to enable it on Linux.'
endif
else
	@printf '%s\n' 'Skipping macOS all-targets check. It runs on macOS or a configured Linux host.'
endif

# Time a block of make sub-targets. Use as:
#   @$(timer_start) \
#       $(MAKE) ... \
#       && $(MAKE) ... \
#   $(call timer_end,Time label)
# Prints "<Time label> time: H:MM:SS" and propagates the block's exit code.
timer_start = _t_start=$$(date +%s); (

define timer_end
); _t_rc=$$?; \
_t_elapsed=$$(( $$(date +%s) - _t_start )); \
printf "$(1) time: %d:%02d:%02d\n" $$(( _t_elapsed / 3600 )) $$(( (_t_elapsed % 3600) / 60 )) $$(( _t_elapsed % 60 )); \
exit $$_t_rc
endef

.PHONY: pre-flight
pre-flight: export CARGO_TARGET_DIR=$(TARGET_DIR)
pre-flight:  #-- Run pre-flight checks (format, tests, build, generated drift, and audit)
	$(call checking,pre-flight readiness)
	@if ! git diff --quiet; then \
		printf "$(RED)ERROR: You have unstaged changes$(RESET)\n"; \
		printf "$(YELLOW)Stage your changes first:$(RESET) git add .\n"; \
		exit 1; \
	fi
	@bash scripts/strip-adapter-env.bash $(MAKE) --no-print-directory pre-flight-steps

# Adapter environment variables are stripped so tests cannot depend on locally
# configured venue credentials (see scripts/strip-adapter-env.bash).
.PHONY: pre-flight-steps
pre-flight-steps: override MAKEOVERRIDES := $(filter-out \
	GITHUB_TOKEN=% GITHUB_TOKEN:=% GH_TOKEN=% GH_TOKEN:=%,$(MAKEOVERRIDES))
pre-flight-steps:
	@set +x; \
		pin_token=$${GITHUB_TOKEN:-$${GH_TOKEN:-}}; \
		unset GITHUB_TOKEN GH_TOKEN; \
		if [ -z "$$pin_token" ]; then \
			pin_token=$$(gh auth token --hostname github.com 2>/dev/null) || pin_token=; \
		fi; \
		if [ -n "$$pin_token" ]; then \
			printf "$(BLUE)> Checking GitHub Action pins$(RESET)\n"; \
			GITHUB_TOKEN="$$pin_token" env -u BASH_ENV -u SHELLOPTS $(check_action_pins); \
		fi
	@unset GITHUB_TOKEN GH_TOKEN; \
	$(timer_start) \
		$(MAKE) --no-print-directory sync \
		&& $(MAKE) --no-print-directory format \
		&& $(MAKE) --no-print-directory check-jiff-features \
		&& $(MAKE) --no-print-directory test-scripts-quiet \
		&& $(MAKE) --no-print-directory check-all-targets \
			CARGO_BUILD_TARGET=host-tuple EXTRA_FEATURES="hypersync,nautilus-common/sbe" \
		&& $(MAKE) --no-print-directory ruff \
		&& { [ "$(HOST_OS)" = Darwin ] || $(MAKE) --no-print-directory check-all-targets-macos; } \
		&& $(MAKE) --no-print-directory check-code-sim \
		&& $(MAKE) --no-print-directory cargo-test-sim \
		&& $(MAKE) --no-print-directory cargo-test-extras \
		&& $(MAKE) --no-print-directory cargo-test-postgres-changed \
		&& $(MAKE) --no-print-directory -o sync-python-dev py-stubs \
		&& $(MAKE) --no-print-directory check-generated-drift \
		&& $(MAKE) --no-print-directory -o sync-python-dev build-debug \
		&& $(MAKE) --no-print-directory -o build-debug pytest \
		&& $(MAKE) --no-print-directory -o build-debug pytest-doctest ty \
		&& $(MAKE) --no-print-directory -o sync pytest-isolated \
		&& $(MAKE) --no-print-directory security-audit \
	$(call timer_end,Pre-flight)

.PHONY: ruff
ruff:  #-- Run ruff linter with automatic fixes
	$(call checking,Python lints)
	$(ruff_check)

.PHONY: clippy
clippy: check-cargo-cooldown  #-- Run clippy linter (check only, workspace lints)
	cargo clippy --locked --all-targets --all-features -- -D warnings

.PHONY: clippy-fix
clippy-fix: check-cargo-cooldown  #-- Run clippy linter with automatic fixes (workspace lints)
	cargo clippy --locked --fix --all-targets --all-features --allow-dirty --allow-staged -- -D warnings

.PHONY: clippy-fix-nightly
clippy-fix-nightly: check-cargo-cooldown  #-- Run clippy linter with the pinned nightly toolchain and automatic fixes (workspace lints + additional strictness)
	# Work around rust-lang/rust#161495 in nightly-2026-08-23
	cargo +$(NIGHTLY_TOOLCHAIN) clippy --locked \
		--config 'target."cfg(all())".rustflags=["-Znext-solver=coherence"]' \
		--fix --all-targets --all-features --allow-dirty --allow-staged -- -D warnings

.PHONY: clippy-strict-audit
clippy-strict-audit: check-cargo-cooldown  #-- Report candidate strict Clippy lints without failing on findings
	python3 -B scripts/clippy-strict-audit.py \
		--features "$(CARGO_FEATURES)" \
		--profile "$(CARGO_CI_PROFILE)"

.PHONY: clippy-pedantic-crate-%
clippy-pedantic-crate-%: check-cargo-cooldown check-clippy-allowances  #-- Audit pedantic and panic-prone lints for one crate (usage: make clippy-pedantic-crate-<crate_name>)
	@allowances="$$(python3 -B scripts/update-clippy-allowances.py --flags)" && \
	cargo clippy --locked --all-targets --all-features -p $* -- -D warnings \
		-W clippy::pedantic \
		-W clippy::todo \
		-W clippy::unwrap_used \
		-W clippy::expect_used $$allowances

.PHONY: check-clippy-allowances
check-clippy-allowances:  #-- Check generated workspace allowances after source pedantic opt-ins
	$(call checking,generated Clippy allowances)
	python3 -B scripts/update-clippy-allowances.py --check

check-code check-code-standard-precision check-code-sim check-all-targets \
	clippy clippy-fix clippy-fix-nightly clippy-strict-audit: check-clippy-allowances

.PHONY: hawk
hawk: check-cargo-cooldown check-hawk-installed  #-- Find unnecessary Rust public surface and restricted visibility
	$(info $(M) Running Hawk visibility checks...)
	cargo hawk check -D warnings

.PHONY: loc
loc: check-tokei-installed  #-- Count Rust and Python lines of code, excluding test data, vendored, and generated code
	tokei --types Rust,Python --hidden \
		--exclude .git \
		--exclude test_data \
		--exclude 'patches/**' \
		--exclude crates/adapters/binance/src/spot/sbe/generated \
		--exclude '*.pyi'

#== Dependencies

.PHONY: outdated
outdated: check-edit-installed  #-- Check for outdated dependencies
	sh scripts/check-outdated.sh
	@printf "\n$(CYAN)Checking tool versions$(RESET)\n"
	@outdated_count=0; \
	for tool in cargo-audit:$(CARGO_AUDIT_VERSION) cargo-binstall:$(CARGO_BINSTALL_VERSION) cargo-codspeed:$(CARGO_CODSPEED_VERSION) cargo-deny:$(CARGO_DENY_VERSION) cargo-edit:$(CARGO_EDIT_VERSION) cargo-fuzz:$(CARGO_FUZZ_VERSION) cargo-hawk:$(CARGO_HAWK_VERSION) cargo-llvm-cov:$(CARGO_LLVM_COV_VERSION) cargo-machete:$(CARGO_MACHETE_VERSION) cargo-nextest:$(CARGO_NEXTEST_VERSION) cargo-vet:$(CARGO_VET_VERSION) cbindgen:$(CBINDGEN_VERSION) flamegraph:$(FLAMEGRAPH_VERSION) lychee:$(LYCHEE_VERSION) tokei:$(TOKEI_VERSION); do \
		name=$${tool%%:*}; current=$${tool##*:}; \
		latest=$$(cargo search $$name --limit 1 2>/dev/null | head -1 | awk -F\" '{print $$2}'); \
		if [ "$$current" != "$$latest" ]; then \
			owner=""; \
			if grep -Fqx "[$$name]" "$${NAUTILUS_ENGINEERING_TOOLS_FILE:-.nautilus-engineering/tools.toml}"; then \
				owner=" [nautilus_engineering]"; \
			fi; \
			printf "$(YELLOW)  $$name: $$current -> $$latest$$owner$(RESET)\n"; \
			outdated_count=$$((outdated_count + 1)); \
		fi; \
	done; \
	[ $$outdated_count -eq 0 ] && printf "$(GREEN)  All tools up to date ✓$(RESET)\n"

.PHONY: update
update: cargo-update install-uv  #-- Update all dependencies (cargo and uv)
	$Q cd python && VIRTUAL_ENV= uv lock --upgrade
	$Q $(MAKE) --no-print-directory socket-scan

.PHONY: install-uv
install-uv:  #-- Install or upgrade uv to the version pinned in the shared tool catalog
	$(info $(M) Ensuring uv $(UV_VERSION) is installed...)
	@if [ "$$(uv --version 2>/dev/null | awk '{print $$2}')" = "$(UV_VERSION)" ]; then \
		printf "$(GREEN)uv $(UV_VERSION) already installed$(RESET)\n"; \
	else \
		curl -LsSf https://astral.sh/uv/$(UV_VERSION)/install.sh | sh; \
	fi

.PHONY: install-tools
install-tools: check-binstall-installed install-uv  #-- Install required development tools at shared and local pinned versions
	toolchain=$$(bash scripts/rust-toolchain.sh) && \
		rustup component add --toolchain "$$toolchain" clippy rust-analyzer
	cargo binstall cargo-binstall --version $(CARGO_BINSTALL_VERSION) --no-confirm --locked \
	&& bash scripts/install-security-tools.sh \
	&& cargo install cargo-codspeed --version $(CARGO_CODSPEED_VERSION) --locked \
	&& cargo install cargo-edit --version $(CARGO_EDIT_VERSION) --locked \
	&& cargo install cargo-fuzz --version $(CARGO_FUZZ_VERSION) --locked \
	&& cargo binstall cargo-hawk --version $(CARGO_HAWK_VERSION) --no-confirm --locked \
	&& cargo install cargo-machete --version $(CARGO_MACHETE_VERSION) --locked \
	&& cargo install cargo-nextest --version $(CARGO_NEXTEST_VERSION) --locked \
	&& cargo install cargo-llvm-cov --version $(CARGO_LLVM_COV_VERSION) --locked \
	&& cargo install cbindgen --version $(CBINDGEN_VERSION) --locked \
	&& cargo install flamegraph --version $(FLAMEGRAPH_VERSION) --locked \
	&& cargo install lychee --version $(LYCHEE_VERSION) --locked \
	&& cargo install rust-code-analysis-cli --version $(RUST_CODE_ANALYSIS_VERSION) --locked \
	&& cargo install tokei --version $(TOKEI_VERSION) --locked \
	&& cargo binstall prek --version $(PREK_VERSION) --no-confirm --locked

.PHONY: install-nightly-tools
install-nightly-tools:  #-- Install the pinned nightly toolchain for Miri and Clippy
	rustup toolchain install "$(NIGHTLY_TOOLCHAIN)" --profile minimal \
		--component clippy,miri,rust-src --no-self-update

#== Security

.PHONY: check-security-tools
check-security-tools:  #-- Verify supply-chain tools match the shared catalog
	VIRTUAL_ENV= uv run --project python --no-sync --no-build -- python scripts/security-audit.py check-tools

.PHONY: security-audit
security-audit:  #-- Run comprehensive security audit (cargo-audit, cargo-deny, cargo-vet, pip-audit, osv-scanner)
	$(call checking,dependency security)
	VIRTUAL_ENV= uv run --project python --no-sync --no-build -- python scripts/security-audit.py run

.PHONY: cargo-deny
cargo-deny: check-deny-installed  #-- Run cargo-deny checks (advisories, sources, bans, licenses)
	cargo deny --all-features check

.PHONY: cargo-vet
cargo-vet: check-vet-installed  #-- Run cargo-vet supply chain audit
	cargo vet

.PHONY: socket-scan
socket-scan:  #-- Scan dependency manifests with Socket and report alerts without failing
	$(info $(M) Running Socket scan...)
	@if ! command -v socket >/dev/null 2>&1; then \
		printf "$(YELLOW)Skipping Socket scan: socket CLI is not installed$(RESET)\n"; \
		printf "Install with: $(CYAN)npm install -g @socketsecurity/cli@%s$(RESET), then run $(CYAN)socket login$(RESET)\n" \
			"$(SOCKET_CLI_VERSION)"; \
	elif ! socket scan create . --repo=nautilus_trader --branch=local --exclude-paths=target \
		--no-interactive --report --markdown; then \
		printf "$(YELLOW)Socket scan found error-level alerts or could not run; see the output above$(RESET)\n"; \
	fi

#== Documentation

.PHONY: docs
docs: check-cargo-cooldown docs-python docs-rust  #-- Build all documentation (Python and Rust)

.PHONY: docs-python
docs-python: sync-python-docs  #-- Build Python documentation with Sphinx
	VIRTUAL_ENV= uv run --project python --no-sync sphinx-build -M html ./docs/api_reference ./api_reference

# Path to extra HTML injected into every rustdoc <head>. Left empty here so the
# markup stays with whichever build supplies it, rather than living in this repo.
RUSTDOC_EXTRA_HEAD ?=

.PHONY: docs-rust
docs-rust: export RUSTDOCFLAGS=--enable-index-page -Zunstable-options $(if $(RUSTDOC_EXTRA_HEAD),--html-in-header $(RUSTDOC_EXTRA_HEAD))
docs-rust: check-cargo-cooldown  #-- Build Rust documentation with cargo doc
	cargo +nightly doc --locked --all-features --no-deps --workspace

.PHONY: check-docsrs
check-docsrs: export DOCS_RS=1
check-docsrs: export RUSTDOCFLAGS=--cfg docsrs -D warnings
check-docsrs: check-cargo-cooldown check-hack-installed #-- Check documentation builds for docs.rs compatibility
	$(Q)bash scripts/ci/check-nightly-toolchain.bash docsrs "$(DOCSRS_TOOLCHAIN)"
	cargo +$(DOCSRS_TOOLCHAIN) hack --workspace --ignore-private --ignore-unknown-features \
		--features arrow,arrow-display,cloud,defi \
		--features example-databento,examples,ffi,high-precision \
		--features hypersync,indicators,live,node,persistence,plugin \
		--features postgres,redis,replay,sbe,simulation,streaming,test-support \
		--features tracing-bridge,transport-sockudo,turmoil \
		doc --locked --no-deps

# markdownlint-cli2 version comes from the pre-commit hook rev so both agree.
MARKDOWNLINT_VERSION := $(shell awk '\
	/markdownlint-cli2/ { found=1 } \
	found && /^[[:space:]]*rev:[[:space:]]*/ { sub(/^v/, "", $$2); print $$2; exit } \
' .pre-commit-config.yaml)
MARKDOWNLINT ?= npx --yes markdownlint-cli2@$(MARKDOWNLINT_VERSION)
MARKDOWN_FILES = $(shell git ls-files '*.md')
MARKDOWNLINT_FILES = $(filter-out CLA.md RELEASES.md,$(MARKDOWN_FILES))

.PHONY: check-markdown
check-markdown:  #-- Lint Markdown with markdownlint-cli2 and check table delimiter padding
	$(info $(M) Checking Markdown)
	@$(MARKDOWNLINT) --config .markdownlint.jsonc $(MARKDOWNLINT_FILES)
	@python3 -B scripts/check-markdown-tables.py $(MARKDOWN_FILES)
	@printf "$(GREEN)Markdown check passed$(RESET)\n"

# Rust doc links are collected into Markdown so lychee parses their `[label](url)` form.
# A dot-directory keeps the file out of the `**/*.md` glob, which would otherwise read it twice.
DOC_LINKS = .tmp-doc-links/doc-links.md

LYCHEE_FLAGS = \
	--verbose \
	--no-progress \
	--exclude-all-private \
	--max-retries 3 \
	--retry-wait-time 5 \
	--timeout 30 \
	--max-concurrency 10 \
	--accept "100..=103,200..=299,429,502..=504"

.PHONY: check-docs-links
check-docs-links:  #-- Check for broken links in documentation (periodic audit)
	$(info $(M) Checking documentation links)
	@git ls-files -- '*.rs' ':(exclude)patches/**' ':(exclude)crates/pyo3-stubgen/src/derive/**' \
		':(exclude)crates/pyo3-stubgen/src/generate/**' ':(exclude)crates/pyo3-stubgen/src/metadata/**' \
		':(exclude)crates/pyo3-stubgen/src/generate.rs' ':(exclude)crates/pyo3-stubgen/src/pyproject.rs' \
		':(exclude)crates/pyo3-stubgen/src/rule_name.rs' ':(exclude)crates/pyo3-stubgen/tests/**' \
		| python3 -B scripts/extract-doc-links.py $(DOC_LINKS)
	@status=0; \
	lychee $(LYCHEE_FLAGS) \
		--include-fragments \
		--fallback-extensions md,py,html \
		--exclude-path .venv \
		--exclude-path target \
		--exclude-path docs/python-api-latest \
		--exclude "file://.*/python-api-latest/.*" \
		"**/*.md" "docs/**/*.py" || status=1; \
	lychee $(LYCHEE_FLAGS) $(DOC_LINKS) || status=1; \
	exit $$status
	@printf "$(GREEN)Link check passed$(RESET)\n"

#== Rust Development

.PHONY: cargo-build
cargo-build: check-cargo-cooldown  #-- Build Rust crates in release mode
	cargo build --locked --release --all-features

.PHONY: check-cargo-cooldown
check-cargo-cooldown:  #-- Check all resolved registry versions before Rust compilation
	$(call checking,Cargo dependency cooldown)
	$Q bash scripts/check-cargo-cooldown.sh --all --cache "$(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),$(TARGET_DIR))/.cargo-cooldown.json"

.PHONY: cargo-update
cargo-update:  #-- Update Rust dependencies (versions from Cargo.toml)
	bash scripts/update-cargo-dependencies.bash

.PHONY: cargo-check
cargo-check: check-cargo-cooldown  #-- Check Rust code without building
	cargo check --locked --workspace --all-features

# Security tool checks
.PHONY: check-deny-installed
check-deny-installed:  #-- Verify the pinned cargo-deny version is installed
	@if ! cargo deny --version >/dev/null 2>&1; then \
		printf "$(YELLOW)cargo-deny %s is required but not installed$(RESET)\n" \
			"$(CARGO_DENY_VERSION)"; \
		printf "Install with: $(CYAN)cargo install cargo-deny --version %s --locked$(RESET)\n" \
			"$(CARGO_DENY_VERSION)"; \
		exit 1; \
	fi
	@INSTALLED=$$(cargo deny --version | awk '{print $$2}'); \
	if [ "$$INSTALLED" != "$(CARGO_DENY_VERSION)" ]; then \
		printf "$(RED)cargo-deny version mismatch: installed %s, expected %s (from the shared tool catalog)$(RESET)\n" \
			"$$INSTALLED" "$(CARGO_DENY_VERSION)"; \
		printf "Install with: $(CYAN)cargo install cargo-deny --version %s --locked$(RESET)\n" \
			"$(CARGO_DENY_VERSION)"; \
		exit 1; \
	fi

.PHONY: check-binstall-installed
check-binstall-installed:  #-- Verify cargo-binstall is installed (one-off prerequisite for install-tools)
	@if ! command -v cargo-binstall >/dev/null 2>&1; then \
		printf "$(YELLOW)cargo-binstall is required but not installed$(RESET)\n"; \
		printf "Install once per machine with: $(CYAN)cargo install cargo-binstall --version %s --locked$(RESET)\n" \
			"$(CARGO_BINSTALL_VERSION)"; \
		printf "See: https://github.com/cargo-bins/cargo-binstall\n"; \
		exit 1; \
	fi

.PHONY: check-vet-installed
check-vet-installed:  #-- Verify cargo-vet is installed
	@if ! cargo vet --version >/dev/null 2>&1; then \
		echo "cargo-vet is not installed. You can install it using 'cargo install cargo-vet'"; \
		exit 1; \
	fi

# Testing tool checks
.PHONY: check-nextest-installed
check-nextest-installed:  #-- Verify cargo-nextest is installed
	@if ! cargo nextest --version >/dev/null 2>&1; then \
		echo "cargo-nextest is not installed. You can install it using 'cargo install cargo-nextest'"; \
		exit 1; \
	fi

.PHONY: check-llvm-cov-installed
check-llvm-cov-installed:  #-- Verify cargo-llvm-cov is installed
	@if ! cargo llvm-cov --version >/dev/null 2>&1; then \
		echo "cargo-llvm-cov is not installed. You can install it using 'cargo install cargo-llvm-cov'"; \
		exit 1; \
	fi

# Cargo utility checks
.PHONY: check-hack-installed
check-hack-installed:  #-- Verify cargo-hack is installed
	@if ! cargo hack --version >/dev/null 2>&1; then \
		echo "cargo-hack is not installed. You can install it using 'cargo install cargo-hack'"; \
		exit 1; \
	fi

.PHONY: check-edit-installed
check-edit-installed:  #-- Verify cargo-edit is installed
	@if ! cargo upgrade --version >/dev/null 2>&1; then \
		echo "cargo-edit is not installed. You can install it using 'cargo install cargo-edit'"; \
		exit 1; \
	fi

.PHONY: check-hawk-installed
check-hawk-installed:  #-- Verify the pinned cargo-hawk version is installed
	@if ! cargo hawk --version >/dev/null 2>&1 || ! command -v cargo-hawk-driver >/dev/null 2>&1; then \
		printf "$(YELLOW)cargo-hawk %s is required but not installed$(RESET)\n" \
			"$(CARGO_HAWK_VERSION)"; \
		printf "Install with: $(CYAN)cargo binstall cargo-hawk --version %s --no-confirm --locked$(RESET)\n" \
			"$(CARGO_HAWK_VERSION)"; \
		exit 1; \
	fi
	@INSTALLED=$$(cargo hawk --version | awk '{print $$3}'); \
	if [ "$$INSTALLED" != "$(CARGO_HAWK_VERSION)" ]; then \
		printf "$(RED)cargo-hawk version mismatch: installed %s, expected %s (from the shared tool catalog)$(RESET)\n" \
			"$$INSTALLED" "$(CARGO_HAWK_VERSION)"; \
		exit 1; \
	fi

.PHONY: check-tokei-installed
check-tokei-installed:  #-- Verify tokei is installed
	@if ! tokei --version >/dev/null 2>&1; then \
		printf "$(YELLOW)tokei %s is required but not installed$(RESET)\n" "$(TOKEI_VERSION)"; \
		printf "Install with: $(CYAN)cargo install tokei --version %s --locked$(RESET)\n" "$(TOKEI_VERSION)"; \
		exit 1; \
	fi

.PHONY: check-features
check-features: check-cargo-cooldown check-hack-installed check-features-defi  #-- Verify crate feature combinations compile correctly
	cargo hack --workspace check --locked --each-feature --all-targets

# Dependents such as nautilus-blockchain enable DeFi in model and common without enabling the
# defi feature of the crates that match on their DeFi variants.
.PHONY: check-features-defi
check-features-defi: check-cargo-cooldown  #-- Verify DeFi match arms compile when only model and common enable defi
	cargo check --locked -p nautilus-backtest -p nautilus-live --all-targets \
		--features python,streaming,nautilus-model/defi,nautilus-common/defi

.PHONY: check-cbindgen-abi
check-cbindgen-abi:  #-- Verify generated C headers preserve the public ABI names
	$(info $(M) Checking cbindgen C ABI)
	$Q bash scripts/ci/check-cbindgen-abi.bash

.PHONY: check-docker-toolchain-pins
check-docker-toolchain-pins:  #-- Check Docker toolchain pins
	$(info $(M) Checking Docker toolchain pins)
	$Q bash scripts/ci/check-docker-toolchain-pins.bash

check_action_pins = bash scripts/ci/check-github-action-shas.sh \
	$$(git ls-files \
		'.github/actions/**/action.yml' \
		'.github/actions/**/action.yaml' \
		'.github/workflows/*.yml' \
		'.github/workflows/*.yaml')

.PHONY: check-github-action-pins
check-github-action-pins:  #-- Check GitHub Action pins
	$(info $(M) Checking GitHub Action pins)
	$Q $(check_action_pins)

.PHONY: check-jiff-features
check-jiff-features:  #-- Check jiff features
	$(call checking,Jiff dependency features)
	$Q bash .pre-commit-hooks/check_jiff_features.sh

.PHONY: check-dependency-features
check-dependency-features:  #-- Check dependency feature policy
	$(info $(M) Checking dependency features)
	$Q python3 -B .pre-commit-hooks/check_dependency_features.py

# The quiet runner preserves stdout on descriptor 9 for progress dots
run_script_test = $Q $(1) $(if $(filter 1,$(SCRIPT_TEST_PROGRESS)),&& printf '.' >&9)

.PHONY: test-scripts
test-scripts: export CI = true
test-scripts:  #-- Run repository script tests
	$(info $(M) Running script tests...)
	$(call run_script_test,bash .pre-commit-hooks/test_cargo_machete.sh)
	$(call run_script_test,bash .pre-commit-hooks/test_check_banner_comments.bash)
	$(call run_script_test,bash .pre-commit-hooks/test_check_cargo_conventions.sh)
	$(call run_script_test,bash .pre-commit-hooks/test_check_comparison_locale.bash)
	$(call run_script_test,bash .pre-commit-hooks/test_check_copyright_year.bash)
	$(call run_script_test,python3 -B .pre-commit-hooks/test_check_dependency_features.py)
	$(call run_script_test,bash .pre-commit-hooks/test_check_docs_conventions.sh)
	$(call run_script_test,bash .pre-commit-hooks/test_check_dst_conventions.sh)
	$(call run_script_test,bash .pre-commit-hooks/test_check_formatting_py.sh)
	$(call run_script_test,bash .pre-commit-hooks/test_check_formatting_rs.sh)
	$(call run_script_test,bash .pre-commit-hooks/test_check_jiff_features.sh)
	$(call run_script_test,bash .pre-commit-hooks/test_check_logging_conventions.sh)
	$(call run_script_test,bash .pre-commit-hooks/test_check_nautilus_conventions.bash)
	$(call run_script_test,bash .pre-commit-hooks/test_check_pyo3_conventions.sh)
	$(call run_script_test,bash .pre-commit-hooks/test_check_tokio_usage.bash)
	$(call run_script_test,bash .pre-commit-hooks/test_check_typos.sh)
	$(call run_script_test,bash .pre-commit-hooks/test_check_unicode_typography.sh)
	$(call run_script_test,bash .pre-commit-hooks/test_check_ustr_conventions.sh)
	$(call run_script_test,bash scripts/ci/test-build-artifact-reuse.bash)
	$(call run_script_test,bash scripts/test-native-path.bash)
	$(call run_script_test,bash scripts/test-adapter-env.bash)
	$(call run_script_test,bash scripts/ci/test-wheel-isolation.bash)
	$(call run_script_test,bash scripts/ci/test-python-isolation-setup.bash)
	$(call run_script_test,bash scripts/ci/test-check-docker-toolchain-pins.bash)
	$(call run_script_test,bash scripts/ci/test-check-nightly-toolchain.bash)
	$(call run_script_test,bash scripts/ci/test-check-nightly-merge-status.bash)
	$(call run_script_test,bash scripts/ci/test-check-python-result.bash)
	$(call run_script_test,bash scripts/ci/test-check-workspace-test-coverage.bash)
	$(call run_script_test,bash scripts/ci/test-configure-r2-aws.bash)
	$(call run_script_test,bash scripts/ci/test-docker-workflow-scripts.bash)
	$(call run_script_test,bash scripts/ci/test-download-artifact-wheel.bash)
	$(call run_script_test,bash scripts/ci/test-nightly-merge-workflow.bash)
	$(call run_script_test,bash scripts/ci/test-package-cli-artifact.bash)
	$(call run_script_test,bash scripts/ci/test-plan.bash)
	$(call run_script_test,bash scripts/ci/test-publish-cargo-crates-check.bash)
	$(call run_script_test,bash scripts/ci/test-publish-cli-r2-upload-installer.bash)
	$(call run_script_test,bash scripts/ci/test-publish-wheels.bash)
	$(call run_script_test,bash scripts/ci/test-release-github-assets.bash)
	$(call run_script_test,python3 -B scripts/ci/test_recover_release.py)
	$(call run_script_test,bash scripts/ci/test-release-verification-retry.bash)
	$(call run_script_test,bash scripts/ci/test-select-attestation-bundle.bash)
	$(call run_script_test,bash scripts/ci/test-tool-version-scripts.bash)
	$(call run_script_test,bash scripts/ci/test-validate-wheel-upload.bash)
	$(call run_script_test,bash scripts/ci/test-verify-published-registries-crates.bash)
	$(call run_script_test,bash scripts/test-check-cargo-cooldown.bash)
	$(call run_script_test,bash scripts/test-check-outdated.bash)
	$(call run_script_test,bash scripts/test-cargo-ci-benches.bash)
	$(call run_script_test,bash scripts/test-clippy-strict-audit.bash)
	$(call run_script_test,python3 -B scripts/test-security-audit.py)
	$(call run_script_test,python3 -B scripts/ci/test_clippy_allowances.py)
	$(call run_script_test,bash scripts/test-update-cargo-dependencies.bash)
	$(call run_script_test,python3 -B scripts/ci/test_check_commit_message.py)
	$(call run_script_test,python3 -B scripts/ci/test_check_test_network.py)
	$(call run_script_test,python3 -B scripts/ci/check_test_network.py)
	@printf "$(GREEN)Script tests passed$(RESET)\n"

.PHONY: test-scripts-quiet
test-scripts-quiet:
	$(call checking,repository scripts)
	@test_scripts_log="$$(mktemp "$${TMPDIR:-/tmp}/nautilus-script-tests.XXXXXX")" || exit $$?; \
	trap 'rm -f "$$test_scripts_log"' EXIT; \
	status=0; \
	$(MAKE) --no-print-directory test-scripts SCRIPT_TEST_PROGRESS=1 9>&1 > "$$test_scripts_log" 2>&1 || status=$$?; \
	printf '\n'; \
	if [ "$$status" -ne 0 ]; then \
		cat "$$test_scripts_log" >&2; \
	fi; \
	exit "$$status"

#== Rust Testing

.PHONY: cargo-test
cargo-test: export RUST_BACKTRACE=1
cargo-test: export NAUTILUS_WORKER_THREADS ?= 2
cargo-test: check-cargo-cooldown check-nextest-installed
cargo-test:  #-- Run all Rust tests (use EXTRA_FEATURES="feature1 feature2" or HYPERSYNC=true)
	$(call checking,Rust workspace tests)
	$(TEST_ENV) cargo nextest run --locked --workspace --lib --tests --features "$(CARGO_FEATURES)" $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) --cargo-profile $(CARGO_CI_PROFILE) $(NEXTEST_OUTPUT_ARGS)

.PHONY: cargo-test-extras
cargo-test-extras:  #-- Run all Rust tests with HyperSync and SBE support (convenience shortcut)
	$(MAKE) cargo-test EXTRA_FEATURES="hypersync,nautilus-common/sbe"

.PHONY: cargo-test-postgres-ci
cargo-test-postgres-ci: export RUST_BACKTRACE=1
cargo-test-postgres-ci: check-cargo-cooldown check-nextest-installed
cargo-test-postgres-ci:  #-- Run focused PostgreSQL tests with the CI bootstrap role split
	$(call checking,PostgreSQL bootstrap tests)
	NEXTEST_PROFILE="$(NEXTEST_PROFILE)" \
	NEXTEST_VERBOSE="$(NEXTEST_VERBOSE)" \
	CARGO_CI_PROFILE="$(CARGO_CI_PROFILE)" \
	POSTGRES_TEST_FEATURES="$(BASE_FEATURES),hypersync,nautilus-common/sbe" \
	$(TEST_ENV) bash scripts/ci/test-postgres-bootstrap.bash

POSTGRES_BOOTSTRAP_INPUTS := schema/sql \
	crates/infrastructure/src/sql/pg.rs \
	crates/infrastructure/tests/integration/test_cache_database_postgres.rs \
	crates/cli/src/database \
	crates/cli/src/bin/cli.rs \
	crates/cli/src/lib.rs \
	crates/cli/src/opt.rs \
	scripts/ci/test-postgres-bootstrap.bash

.PHONY: cargo-test-postgres-changed
cargo-test-postgres-changed:  #-- Run PostgreSQL bootstrap tests when related staged files change
	@if git diff --cached --quiet -- $(POSTGRES_BOOTSTRAP_INPUTS); then \
		printf "$(YELLOW)Skipping PostgreSQL bootstrap tests: no related staged files changed$(RESET)\n"; \
	else \
		$(MAKE) --no-print-directory cargo-test-postgres-ci; \
	fi

# Doctests need their own target because `cargo nextest` cannot run them.
# The scheduled nightly test workflow runs them separately from regular CI.
.PHONY: cargo-test-doc
cargo-test-doc: export RUST_BACKTRACE=1
cargo-test-doc: check-cargo-cooldown  #-- Run Rust doctests (examples in `///` and `//!` comments)
	$(info $(M) Running Rust doctests...)
	@doctest_log="$$(mktemp "$${TMPDIR:-/tmp}/nautilus-doctest.XXXXXX")"; \
	trap 'rm -f "$$doctest_log"' EXIT; \
	if $(TEST_ENV) cargo test --locked --quiet --doc --workspace --features "$(CARGO_FEATURES)" --profile $(CARGO_CI_PROFILE) $(FAIL_FAST_FLAG) $(DOCTEST_HARNESS_ARGS) >"$$doctest_log" 2>&1; then \
		:; \
	else \
		status=$$?; \
		cat "$$doctest_log"; \
		exit $$status; \
	fi

# Both core and adapter targets use identical --workspace --features flags so
# cargo sees the same feature union and does not recompile between runs.
# The -E filterset selects which tests to execute.
CORE_FILTERSET := $(subst $(eval ) , + ,$(foreach crate,$(CORE_CRATES),package($(crate))))
ADAPTER_FILTERSET := $(subst $(eval ) , + ,$(foreach crate,$(ADAPTER_CRATES),package($(crate))))

.PHONY: cargo-test-core-local
cargo-test-core-local: export RUST_BACKTRACE=1
cargo-test-core-local: check-cargo-cooldown check-nextest-installed
cargo-test-core-local:  #-- Run Rust tests for core crates only with direct package selection (fast local compile)
ifeq ($(NEXTEST_VERBOSE),true)
	$(info $(M) Running Rust tests for core crates with direct package selection...)
else
	$(info $(M) Running Rust tests for core crates with direct package selection (showing summary and failures only)...)
endif
	$(TEST_ENV) cargo nextest run --locked $(foreach crate,$(CORE_CRATES),-p $(crate)) --lib --tests --features "$(CORE_SELECTED_FEATURES)" $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) --cargo-profile $(CARGO_CI_PROFILE) $(NEXTEST_OUTPUT_ARGS)

.PHONY: cargo-test-core-selected
# CI uses direct package selection so core jobs do not compile adapter test binaries.
# This intentionally avoids workspace feature unification from adapter crates.
cargo-test-core-selected: check-cargo-cooldown cargo-test-core-local  #-- Run Rust tests for core crates with direct package selection

.PHONY: cargo-test-core
cargo-test-core: export RUST_BACKTRACE=1
cargo-test-core: check-cargo-cooldown check-nextest-installed
cargo-test-core:  #-- Run Rust tests for core crates with workspace compilation
ifeq ($(NEXTEST_VERBOSE),true)
	$(info $(M) Running Rust tests for core crates...)
else
	$(info $(M) Running Rust tests for core crates (showing summary and failures only)...)
endif
	$(TEST_ENV) cargo nextest run --locked --workspace --lib --tests --features "$(CARGO_FEATURES)" -E '$(CORE_FILTERSET)' $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) --cargo-profile $(CARGO_CI_PROFILE) $(NEXTEST_OUTPUT_ARGS)

.PHONY: cargo-test-adapters
cargo-test-adapters: export RUST_BACKTRACE=1
cargo-test-adapters: check-cargo-cooldown check-nextest-installed
cargo-test-adapters:  #-- Run Rust tests for the workspace-compiled adapter lane
ifeq ($(NEXTEST_VERBOSE),true)
	$(info $(M) Running Rust tests for the workspace-compiled adapter lane...)
else
	$(info $(M) Running Rust tests for the workspace-compiled adapter lane (showing summary and failures only)...)
endif
	$(TEST_ENV) cargo nextest run --locked --workspace --lib --tests --features "$(CARGO_FEATURES)" -E '$(ADAPTER_FILTERSET)' $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) --cargo-profile $(CARGO_CI_PROFILE) $(NEXTEST_OUTPUT_ARGS)

# DST simulation smoke test. Nextest compiles every selected lib/test target
# before applying its filter, so the standard-precision run is also the compile
# gate without a separate build. Feature-coherent runs execute every test that
# is sim-compatible today: all of nautilus-common, nautilus-event-store,
# nautilus-network, and nautilus-execution, plus the audited adapters' integration dst
# tests and FinFeed's library and integration tests without adapter default features.
# Transport-bound and thread-blocking tests are gated out at the source. The lane
# also runs the LiveNode startup reconciliation timeout regression and the
# cross-crate seam pinning tests in nautilus-core.
# Precision-sensitive common and execution tests also run under `high-precision`,
# so the seam-routed code paths are exercised under both `QuantityRaw` /
# `PriceRaw` widths (u64 vs u128). See docs/concepts/dst.md for the full
# DST scope.
.PHONY: cargo-test-sim
cargo-test-sim: export RUST_BACKTRACE=1
cargo-test-sim: export RUSTFLAGS := $(SIM_RUSTFLAGS) $(RUSTFLAGS)
cargo-test-sim: check-cargo-cooldown check-nextest-installed
cargo-test-sim:  #-- Run DST simulation smoke tests (cfg madsim + simulation feature)
	$(call checking,Rust DST tests)
	$(TEST_ENV) cargo nextest run --locked $(SIM_PACKAGES) --lib --tests --features simulation -E '$(SIM_FILTERSET)' $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) --cargo-profile $(CARGO_CI_PROFILE) $(NEXTEST_OUTPUT_ARGS)
	$(call checking,Rust adapter DST integration tests)
	$(TEST_ENV) cargo nextest run --locked $(SIM_ADAPTER_PACKAGES) --lib --test integration --no-default-features --features simulation -E '$(SIM_ADAPTER_FILTERSET)' $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) --cargo-profile $(CARGO_CI_PROFILE) $(NEXTEST_OUTPUT_ARGS)
	$(call checking,Rust high-precision DST tests)
	$(TEST_ENV) cargo nextest run --locked $(SIM_HIGH_PRECISION_PACKAGES) --lib --tests --features "simulation,high-precision" $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) --cargo-profile $(CARGO_CI_PROFILE) $(NEXTEST_OUTPUT_ARGS)

.PHONY: cargo-test-core-debug
cargo-test-core-debug: export RUST_BACKTRACE=1
cargo-test-core-debug: check-cargo-cooldown check-nextest-installed
cargo-test-core-debug:  #-- Run Rust tests for core crates (debug profile)
	$(TEST_ENV) cargo nextest run --locked --workspace --lib --tests --features "$(CARGO_FEATURES)" -E '$(CORE_FILTERSET)' $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) $(NEXTEST_OUTPUT_ARGS)

.PHONY: cargo-test-core-local-debug
cargo-test-core-local-debug: export RUST_BACKTRACE=1
cargo-test-core-local-debug: check-cargo-cooldown check-nextest-installed
cargo-test-core-local-debug:  #-- Run Rust tests for core crates with direct package selection (debug profile)
	$(TEST_ENV) cargo nextest run --locked $(foreach crate,$(CORE_CRATES),-p $(crate)) --lib --tests --features "$(CORE_SELECTED_FEATURES)" $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) $(NEXTEST_OUTPUT_ARGS)

.PHONY: cargo-test-lib
cargo-test-lib: export RUST_BACKTRACE=1
cargo-test-lib: check-cargo-cooldown check-nextest-installed
cargo-test-lib:  #-- Run Rust library tests only with high precision
	$(TEST_ENV) cargo nextest run --locked --lib --workspace --no-default-features --features "$(BASE_FEATURES),test-support" $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) --cargo-profile $(CARGO_CI_PROFILE) $(NEXTEST_OUTPUT_ARGS)

.PHONY: cargo-test-standard-precision
cargo-test-standard-precision: export RUST_BACKTRACE=1
cargo-test-standard-precision: check-cargo-cooldown check-nextest-installed
cargo-test-standard-precision:  #-- Run Rust tests with standard precision (debug profile)
	$(TEST_ENV) cargo nextest run --locked $(STANDARD_PRECISION_ARGS) $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) $(NEXTEST_OUTPUT_ARGS)

.PHONY: cargo-test-debug
cargo-test-debug: export RUST_BACKTRACE=1
cargo-test-debug: check-cargo-cooldown check-nextest-installed
cargo-test-debug:  #-- Run Rust tests with high precision (debug profile)
	$(TEST_ENV) cargo nextest run --locked --workspace --lib --tests --features "$(BASE_FEATURES)" $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) $(NEXTEST_OUTPUT_ARGS)

.PHONY: cargo-test-coverage
cargo-test-coverage: check-cargo-cooldown check-nextest-installed check-llvm-cov-installed
cargo-test-coverage:  #-- Run Rust tests with coverage reporting
	$(TEST_ENV) cargo llvm-cov nextest --locked --workspace --lib --tests --features "$(CARGO_FEATURES)"

# Library tests for a single crate
#
# Invoke as:
#   make cargo-test-crate-<crate_name>
# Examples:
#   make cargo-test-crate-nautilus-model
#   make cargo-test-crate-nautilus-live
#
# Enables all crate features except extension-module (which requires a Python
# interpreter at link time). Feature list is resolved by crate-test-features.sh.

.PHONY: cargo-test-crate-%
cargo-test-crate-%: export RUST_BACKTRACE=1
cargo-test-crate-%: check-nextest-installed
cargo-test-crate-%: check-cargo-cooldown  #-- Run Rust tests for a specific crate (usage: make cargo-test-crate-<crate_name>)
	$(TEST_ENV) cargo nextest run --locked --lib $(FAIL_FAST_FLAG) --profile $(NEXTEST_PROFILE) --cargo-profile $(CARGO_CI_PROFILE) -p $* --features "$$(./scripts/crate-test-features.sh $*)" $(NEXTEST_OUTPUT_ARGS)

.PHONY: cargo-test-coverage-crate-%
cargo-test-coverage-crate-%: export RUST_BACKTRACE=1
cargo-test-coverage-crate-%: check-nextest-installed check-llvm-cov-installed
cargo-test-coverage-crate-%: check-cargo-cooldown  #-- Run Rust tests with coverage reporting for a specific crate (usage: make cargo-test-coverage-crate-<crate_name>)
	$(TEST_ENV) cargo llvm-cov nextest --locked --lib $(FAIL_FAST_FLAG) --cargo-profile nextest -p $* $(if $(FEATURES),--features "$(FEATURES)")

.PHONY: cargo-test-coverage-html
cargo-test-coverage-html: check-cargo-cooldown check-nextest-installed check-llvm-cov-installed
cargo-test-coverage-html:  #-- Run Rust tests with HTML coverage report (opens in browser)
	$(TEST_ENV) cargo llvm-cov nextest --locked --workspace --lib --tests --features "$(CARGO_FEATURES)" --html --open

.PHONY: cargo-test-coverage-crate-html-%
cargo-test-coverage-crate-html-%: export RUST_BACKTRACE=1
cargo-test-coverage-crate-html-%: check-nextest-installed check-llvm-cov-installed
cargo-test-coverage-crate-html-%: check-cargo-cooldown  #-- Run coverage for specific crate with HTML report (usage: make cargo-test-coverage-crate-html-<crate_name>)
	$(TEST_ENV) cargo llvm-cov nextest --locked --lib $(FAIL_FAST_FLAG) --cargo-profile nextest -p $* $(if $(FEATURES),--features "$(FEATURES)") --html --open

# Miri (UB detection)
#
# Runs library and selected integration tests under Miri to detect undefined
# behavior: invalid pointer operations, aliasing violations (Stacked/Tree
# Borrows), uninitialised reads, and unsound `unsafe` impls. Requires a nightly
# toolchain with the `miri` component installed.
#
# Features: `ffi`, `python`, `extension-module`, and `defi` are intentionally
# disabled. Miri cannot execute Python interpreter calls or most foreign FFI,
# and `defi` pulls in `alloy-primitives`, which is out of scope here. The
# `--lib` filter keeps doctests out of the run as well.
#
# Proptest cases are dialed down via `PROPTEST_CASES` since Miri is roughly
# 10-100x slower than native execution. `MIRIFLAGS` enables disable-isolation
# so tests that read environment variables (e.g. PATH probes) work. Most runs
# use strict provenance; the collections slice uses permissive provenance to
# match arc-swap's Miri policy.

# Override these on the command line if needed, e.g.:
#   make cargo-miri-core MIRI_TOOLCHAIN=nightly
#   make cargo-miri-core MIRI_CORE_FILTER=...
#   make cargo-miri-core MIRI_CORE_ARC_SWAP_FILTER=...
#   make cargo-miri-plugin MIRI_PLUGIN_FILTER=...
#   make cargo-miri-plugin MIRI_PLUGIN_PANIC_FILTER=...
#   make cargo-miri-plugin MIRI_PLUGIN_MANIFEST_FILTER=...
MIRI_TOOLCHAIN ?= $(shell bash scripts/tool-version.sh miri)
MIRI_FLAGS ?= -Zmiri-disable-isolation -Zmiri-strict-provenance
MIRI_CORE_ARC_SWAP_FLAGS ?= -Zmiri-disable-isolation -Zmiri-permissive-provenance
MIRI_PLUGIN_PANIC_FLAGS ?= $(MIRI_FLAGS) -Zmiri-ignore-leaks
MIRI_PLUGIN_MANIFEST_FLAGS ?= $(MIRI_FLAGS) -Zmiri-ignore-leaks
MIRI_PROPTEST_CASES ?= 4

# Default test filters target modules with `unsafe` blocks or hand-rolled
# pointer/integer code where Miri provides the most signal. Miri runs ~10-100x
# slower than native, so we narrow the default scope; pass the override above
# (or `MIRI_CORE_FILTER=`) to widen it.
# Exhaustive date and byte sweeps are inexpensive natively and costly under Miri
MIRI_CORE_FILTER ?= -E 'test(/^(string::stack_str|nanos|uuid|hex|correctness|datetime)::/) \
	and not test(=datetime::tests::test_formatters_match_jiff_on_every_representable_utc_day) \
	and not test(=hex::tests::test_decode_checks_every_byte_across_wide_chunks) \
	and not test(=nanos::tests::test_digit_parser_validates_every_byte_position)'
# `collections::` covers AtomicMap/AtomicSet, which are backed by arc-swap.
# arc-swap runs Miri with permissive provenance, so use the same provenance
# policy for this slice while keeping strict provenance for in-tree pointer code.
MIRI_CORE_ARC_SWAP_FILTER ?= -E 'test(/^collections::/)'
MIRI_CORE_FFI_FILTER ?= ffi::cvec::tests
# `test_price_to_order_id_{comprehensive_collision_check,realistic_orderbook_prices}`
# iterate over the full price space to verify hash uniqueness. They run for
# multiple hours under the Miri interpreter and exercise no unsafe, so we skip
# them here while keeping the rest of `orderbook::` in scope.
MIRI_MODEL_FILTER ?= -E 'test(/^(types::|identifiers::|orderbook::)/) and not test(=orderbook::aggregation::tests::test_price_to_order_id_comprehensive_collision_check) and not test(=orderbook::aggregation::tests::test_price_to_order_id_realistic_orderbook_prices)'
# Keep the plug-in Miri lane focused on the ABI boundary and panic guards.
# Manifest fixtures model static cdylib storage with `Box::leak`, so that slice
# runs with leak detection disabled while the boundary tests stay strict.
# Panicking payload destructors deliberately leak their replacement payloads,
# keep those tests separate so ordinary panic paths still check for leaks.
MIRI_PLUGIN_PANIC_TESTS := test(/^panic::tests::(drop_payload_swallows_panicking_drop|guard_survives_panic_any_with_panicking_drop|guard_contains_successive_panicking_payload_destructors|guards_contain_panicking_logger_payloads)$$/)
MIRI_PLUGIN_FILTER ?= -E 'test(/^(boundary|panic)::/) and not ($(MIRI_PLUGIN_PANIC_TESTS))'
MIRI_PLUGIN_PANIC_FILTER ?= -E '$(MIRI_PLUGIN_PANIC_TESTS)'
MIRI_PLUGIN_MANIFEST_FILTER ?= -E 'test(/^manifest::/)'

.PHONY: check-miri-toolchain
check-miri-toolchain:
	$(Q)bash scripts/ci/check-nightly-toolchain.bash miri

.PHONY: check-miri-installed
check-miri-installed: check-miri-toolchain
	@if ! cargo +$(MIRI_TOOLCHAIN) miri --version >/dev/null 2>&1; then \
		echo "cargo-miri is not installed for toolchain $(MIRI_TOOLCHAIN)"; \
		echo "Install with: rustup toolchain install $(MIRI_TOOLCHAIN) --component miri"; \
		exit 1; \
	fi

.PHONY: cargo-miri-core
cargo-miri-core: export RUST_BACKTRACE=1
cargo-miri-core: export PROPTEST_CASES=$(MIRI_PROPTEST_CASES)
cargo-miri-core: check-cargo-cooldown check-miri-installed check-nextest-installed
cargo-miri-core:  #-- Run nautilus-core library tests under Miri to detect UB
	$(info $(M) Running nautilus-core tests under Miri with strict provenance (filter: $(MIRI_CORE_FILTER))...)
	MIRIFLAGS="$(MIRI_FLAGS)" $(TEST_ENV) cargo +$(MIRI_TOOLCHAIN) miri nextest run --locked -p nautilus-core --no-default-features --lib $(MIRI_CORE_FILTER)
	$(info $(M) Running nautilus-core collections tests under Miri with permissive provenance (filter: $(MIRI_CORE_ARC_SWAP_FILTER))...)
	MIRIFLAGS="$(MIRI_CORE_ARC_SWAP_FLAGS)" $(TEST_ENV) cargo +$(MIRI_TOOLCHAIN) miri nextest run --locked -p nautilus-core --no-default-features --lib $(MIRI_CORE_ARC_SWAP_FILTER)
	$(info $(M) Running nautilus-core CVec FFI tests under Miri (filter: $(MIRI_CORE_FFI_FILTER))...)
	MIRIFLAGS="$(MIRI_FLAGS)" $(TEST_ENV) cargo +$(MIRI_TOOLCHAIN) miri test --locked -p nautilus-core --lib --features ffi $(MIRI_CORE_FFI_FILTER)

.PHONY: cargo-miri-core-ffi
cargo-miri-core-ffi: export RUST_BACKTRACE=1
cargo-miri-core-ffi: export MIRIFLAGS=$(MIRI_FLAGS)
cargo-miri-core-ffi: check-cargo-cooldown check-miri-installed
cargo-miri-core-ffi:  #-- Run CVec FFI tests under Miri
	$(TEST_ENV) cargo +$(MIRI_TOOLCHAIN) miri test --locked -p nautilus-core --lib --features ffi $(MIRI_CORE_FFI_FILTER)

.PHONY: cargo-miri-model
cargo-miri-model: export RUST_BACKTRACE=1
cargo-miri-model: export MIRIFLAGS=$(MIRI_FLAGS)
cargo-miri-model: export PROPTEST_CASES=$(MIRI_PROPTEST_CASES)
cargo-miri-model: check-cargo-cooldown check-miri-installed check-nextest-installed
cargo-miri-model:  #-- Run nautilus-model library tests under Miri to detect UB
	$(info $(M) Running nautilus-model tests under Miri (filter: $(MIRI_MODEL_FILTER))...)
	$(TEST_ENV) cargo +$(MIRI_TOOLCHAIN) miri nextest run --locked -p nautilus-model --no-default-features --lib $(MIRI_MODEL_FILTER)

.PHONY: cargo-miri-plugin
cargo-miri-plugin: export RUST_BACKTRACE=1
cargo-miri-plugin: export PROPTEST_CASES=$(MIRI_PROPTEST_CASES)
cargo-miri-plugin: check-cargo-cooldown check-miri-installed check-nextest-installed
cargo-miri-plugin:  #-- Run nautilus-plugin boundary and manifest tests under Miri
	$(info $(M) Running nautilus-plugin library tests under Miri (filter: $(MIRI_PLUGIN_FILTER))...)
	MIRIFLAGS="$(MIRI_FLAGS)" \
		$(TEST_ENV) cargo +$(MIRI_TOOLCHAIN) miri nextest run --locked \
		-p nautilus-plugin \
		--no-default-features \
		--lib \
		$(MIRI_PLUGIN_FILTER)
	$(info $(M) Running nautilus-plugin panicking payload tests under Miri (filter: $(MIRI_PLUGIN_PANIC_FILTER))...)
	# Nextest isolates each test; run the logger child directly because Miri cannot spawn it
	NAUTILUS_TEST_PANIC_LOGGER_CHILD=1 MIRIFLAGS="$(MIRI_PLUGIN_PANIC_FLAGS)" \
		$(TEST_ENV) cargo +$(MIRI_TOOLCHAIN) miri nextest run --locked \
		-p nautilus-plugin \
		--no-default-features \
		--lib \
		$(MIRI_PLUGIN_PANIC_FILTER)
	$(info $(M) Running nautilus-plugin manifest tests under Miri (filter: $(MIRI_PLUGIN_MANIFEST_FILTER))...)
	MIRIFLAGS="$(MIRI_PLUGIN_MANIFEST_FLAGS)" \
		$(TEST_ENV) cargo +$(MIRI_TOOLCHAIN) miri nextest run --locked \
		-p nautilus-plugin \
		--no-default-features \
		--lib \
		$(MIRI_PLUGIN_MANIFEST_FILTER)

.PHONY: cargo-miri
cargo-miri: check-cargo-cooldown  #-- Run Miri across the in-scope foundational and plug-in crates
	$(MAKE) cargo-miri-core
	$(MAKE) cargo-miri-model
	$(MAKE) cargo-miri-plugin

# Benchmarks
#
# List of crates whose criterion/iai benches run in the performance workflow
CI_BENCH_CRATES := nautilus-core nautilus-model nautilus-common \
	nautilus-execution nautilus-backtest nautilus-live

# CodSpeed excludes iai, iter_custom, with_filter, OS-dependent, and concurrent benchmarks
CODSPEED_BENCH_CRATES := nautilus-core nautilus-model nautilus-common nautilus-execution
CODSPEED_BENCH_TARGETS := \
	datetime math stack_str identifier_comparison decimal_deserialization hash_map hex \
	to_snake_case urlencoding \
	greeks_criterion black_scholes_criterion fixed_precision_criterion \
	f64_vs_decimal_to_price_quantity money_criterion price_criterion quantity_criterion \
	expressions_criterion order_fills_criterion position_replay_criterion \
	cache_orders cache_query_sets cache_xrate client_order_id order_list_id position_id matching \
	msgbus mstr throttler
CODSPEED_BENCH_ARGS := $(addprefix --package ,$(CODSPEED_BENCH_CRATES)) \
	$(addprefix --bench ,$(CODSPEED_BENCH_TARGETS))

# NOTE:
# - We invoke `cargo bench` *once per crate* to avoid the well-known
#   "mixed panic strategy" linker error that appears when crates which specify
#   different `panic` strategies (e.g. `abort` for cdylib/staticlib targets vs
#   `unwind` for Criterion) are linked into the *same* benchmark binary.
# - Cargo will still reuse compiled artifacts between iterations, so the cost
#   of the extra invocations is marginal while the linker remains happy.

.PHONY: cargo-ci-benches
cargo-ci-benches: check-cargo-cooldown  #-- Run Rust benches for the crates included in the CI performance workflow
	@for crate in $(CI_BENCH_CRATES); do \
	  echo "Running benches for $$crate"; \
	  VALGRIND_OPTS="$${VALGRIND_OPTS:+$$VALGRIND_OPTS }--cachegrind:cache-sim=yes" \
	  cargo bench --locked -p $$crate --profile bench --benches --no-fail-fast || exit $$?; \
	done

.PHONY: cargo-codspeed-build
cargo-codspeed-build: check-cargo-cooldown  #-- Build the selected Rust benchmarks for CodSpeed CPU simulation
	cargo codspeed build --locked --measurement-mode simulation $(CODSPEED_BENCH_ARGS)

.PHONY: cargo-codspeed-run
cargo-codspeed-run:  #-- Run the selected Rust benchmarks previously built for CodSpeed
	cargo codspeed run --measurement-mode simulation $(CODSPEED_BENCH_ARGS)

#== Docker

# Cleanup removes the target directory holding the cooldown cache, so it must
# finish before the check rather than race it or delete its result.
ifneq ($(filter docker-build,$(MAKECMDGOALS)),)
check-cargo-cooldown: | clean
endif

.PHONY: docker-build
docker-build: check-cargo-cooldown clean  #-- Build Docker image for NautilusTrader
	bash scripts/ci/docker-pull-retry.sh $(IMAGE_FULL) || bash scripts/ci/docker-pull-retry.sh $(IMAGE):nightly || true
	bash scripts/ci/docker-pull-retry.sh --from-dockerfile .docker/nautilus_trader.dockerfile
	docker build -f .docker/nautilus_trader.dockerfile --platform linux/x86_64 -t $(IMAGE_FULL) .

.PHONY: docker-build-force
docker-build-force: check-cargo-cooldown  #-- Force rebuild Docker image without cache
	bash scripts/ci/docker-pull-retry.sh --from-dockerfile .docker/nautilus_trader.dockerfile
	docker build --no-cache -f .docker/nautilus_trader.dockerfile -t $(IMAGE_FULL) .

.PHONY: docker-push
docker-push:  #-- Push Docker image to registry
	docker push $(IMAGE_FULL)

.PHONY: docker-build-jupyter
docker-build-jupyter:  #-- Build JupyterLab Docker image
	docker build -f .docker/jupyterlab.dockerfile --platform linux/x86_64 -t $(IMAGE):jupyter .

.PHONY: docker-push-jupyter
docker-push-jupyter:  #-- Push JupyterLab Docker image to registry
	docker push $(IMAGE):jupyter

.PHONY: init-services
init-services:  #-- Initialize development services eg. for integration tests (start containers and setup database)
	$(info $(M) Initializing development services...)
	@$(MAKE) start-services
	@printf "$(PURPLE)Waiting for PostgreSQL to be ready...$(RESET)\n"
	@sleep 10
	@$(MAKE) init-db

.PHONY: start-services
start-services:  #-- Start development services (without reinitializing database)
	$(info $(M) Starting development services...)
	@set -e; \
	images=$$(docker compose -f .docker/docker-compose.yml config --images); \
	for image in $$images; do \
		bash scripts/ci/docker-pull-retry.sh "$$image"; \
	done
	docker compose -f .docker/docker-compose.yml up -d

.PHONY: stop-services
stop-services:  #-- Stop development services (preserves data)
	$(info $(M) Stopping development services...)
	docker compose -f .docker/docker-compose.yml down

.PHONY: purge-services
purge-services:  #-- Purge all development services (stop containers and remove volumes)
	$(info $(M) Purging integration test services...)
	docker compose -f .docker/docker-compose.yml down -v

.PHONY: init-db
init-db:  #-- Initialize PostgreSQL database schema
	$(info $(M) Initializing PostgreSQL database schema...)
	cat schema/sql/types.sql schema/sql/tables.sql schema/sql/functions.sql schema/sql/partitions.sql | docker exec -i nautilus-database psql -U nautilus -d nautilus

#== Python Testing

PYTHON_TEST_ENV = PYTHONWARNDEFAULTENCODING=1 PYTHONWARNINGS="$(if $(PYTHONWARNINGS),$(PYTHONWARNINGS)$(comma))error::EncodingWarning,ignore::EncodingWarning:plotly.validator_cache"

# `pytest -n logical` reads this pytest-xdist worker count, capped by host CPU count like the
# Rust defaults. Override with PYTEST_XDIST_AUTO_NUM_WORKERS when needed
ifeq ($(origin PYTEST_XDIST_AUTO_NUM_WORKERS),undefined)
export PYTEST_XDIST_AUTO_NUM_WORKERS := $(shell \
	n='$(HOST_CPU_COUNT)'; \
	[ "$$n" -gt 32 ] && n=32; \
	printf '%s' "$$n")
endif

.PHONY: pytest-collect-fast
ifneq ($(strip $(PYTHON_EXTENSION_PATH) $(PYTHON_EDITABLE_BUILDS)),)
pytest-collect-fast: sync
endif
pytest-collect-fast pytest-isolated: $(PYTHON_EDITABLE_BUILDS)
pytest-collect-fast:  #-- Collect Python tests against the existing extension
	@if [ -z "$(strip $(PYTHON_EXTENSION_PATH) $(PYTHON_EDITABLE_BUILDS))" ]; then \
		printf "$(YELLOW)Skipping Python test collection: run \`make build-debug\` first$(RESET)\n"; \
	else \
		printf "$(M) Collecting Python tests without rebuilding...\n"; \
		cd python && $(PYTHON_TEST_ENV) VIRTUAL_ENV= $(TEST_ENV) uv run --no-sync pytest tests/ --collect-only -q; \
	fi

.PHONY: pytest
pytest: build-debug  #-- Run Python tests
	$(call checking,Python tests)
	$Q cd python && $(PYTHON_TEST_ENV) VIRTUAL_ENV= $(TEST_ENV) uv run --no-sync pytest -qq -rfE -n logical tests/ --ignore=tests/unit/test_live_node.py
	$(call checking,Python live node tests)
	$Q cd python && $(PYTHON_TEST_ENV) VIRTUAL_ENV= $(TEST_ENV) uv run --no-sync pytest -qq -rfE tests/unit/test_live_node.py

.PHONY: pytest-isolated
pytest-isolated: sync  #-- Check the existing Python build outside the source checkout
	$(call checking,Python package isolation)
	$Q CHECKING_COLOR="$(BLUE)" CHECKING_RESET="$(RESET)" $(TEST_ENV) bash scripts/test-python-isolation.bash

.PHONY: pytest-doctest
pytest-doctest: build-debug  #-- Run supported Python doctests
	$(call checking,Python doctests)
	$Q $(TEST_ENV) bash scripts/ci/test-python-doctests.bash "$(CURDIR)/python"

.PHONY: pytest-memray
pytest-memray: build-debug  #-- Run Python memory leak tests with Memray
	$(info $(M) Running Python memory leak tests...)
	$Q cd python && $(PYTHON_TEST_ENV) VIRTUAL_ENV= $(TEST_ENV) uv run --no-sync pytest -qq -rfE tests/memleak/

.PHONY: ty
ty: build-debug  #-- Type-check Python examples
	$(call checking,Python example types)
	$Q bash scripts/ci/check-python-types.bash python examples

#== CLI Tools

.PHONY: install-cli
install-cli: check-cargo-cooldown  #-- Install Nautilus CLI tool from source
	cargo install --path crates/cli --bin nautilus --locked --force

#== Internal

.PHONY: help
help:  #-- Show this help message and exit
	@printf "NautilusTrader Makefile\n\n"
	@printf "$(GRAY)Requires GNU Make. Windows users can install it via MSYS2 or WSL.$(RESET)\n\n"
	@printf "$(GREEN)Usage:$(RESET) make $(CYAN)<target>$(RESET)\n\n"
	@printf "$(GRAY)Tips: Use $(CYAN)make <target> V=1$(GRAY) for verbose output$(RESET)\n"
	@printf "$(GRAY)      Use $(CYAN)make <target> NEXTEST_VERBOSE=true$(GRAY) for verbose Nextest output$(RESET)\n\n"

	@printf "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⣀⣀⣀⡤⠤⠤⠤⠤⠤⠤⠤⢤⡀⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⠀⠀⠀⠀⠀⠀⠀⢀⣠⠤⠖⠚⠉⠁⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⣸⠁⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⠀⠀⠀⠀⢀⣠⠖⠋⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⣀⡴⠚⠁⠀⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⠀⠀⢀⡴⠋⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢀⡞⠁⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⠀⣠⠏⠀⠀⠀⠀⠀⠀⠀⠀⢀⣠⠤⠖⠒⠒⠒⠒⠋⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⠀⡇⠀⠀⠀⠀⠀⠀⠀⢀⡖⠋⣠⢴⢪⠞⣩⢟⡭⠵⢤⣤⣀⠀⠀⠀⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⣦⡙⠦⣄⡀⠀⢀⣠⠴⠋⢠⡐⣇⢸⡘⢦⡇⣏⡴⣋⡭⠖⠮⢥⡀⠀⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⢸⡉⠓⠦⠭⠭⠭⠴⣺⠃⠸⣷⢬⣓⣛⠒⠩⣌⢡⡷⢒⣫⠭⣝⡛⠆⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⠀⠙⠦⢤⣀⣠⠤⠞⣡⠞⡆⠺⣭⣭⡷⢇⣷⡻⠡⠾⣛⣒⠦⢤⡙⡆⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⠀⠈⠳⣖⠒⠒⠒⠋⠁⣠⠇⡼⢦⠀⣌⡉⢥⣄⣛⡻⢥⡈⠉⢳⡙⠇⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⠀⠀⠀⠈⠙⣒⣒⣒⣋⡥⠞⠁⣸⠃⡇⠙⢦⢹⠀⠙⡆⢳⢀⡴⠃⠀⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⠀⠀⠀⠀⠀⠈⠙⠒⠦⠤⠴⣚⣡⠞⠁⣠⠏⡼⢀⣠⠇⠞⠋⠀⠀⠀⠀⠀⠀⠀⠀⠀\n"
	@printf "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠉⠉⠉⠉⠉⠑⠚⠋⠉⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀\n"

	@awk '\
	BEGIN { \
		FS = ":.*#--"; \
		target_maxlen = 0; \
		GREEN = "\033[0;32m"; \
		CYAN = "\033[0;36m"; \
		RESET = "\033[0m"; \
	} \
	/^[$$()% a-zA-Z0-9_-]+:.*?#--/ { \
		if (length($$1) > target_maxlen) target_maxlen = length($$1); \
		targets[NR] = $$1; descriptions[NR] = $$2; \
	} \
	/^#==/ { \
		groups[NR] = substr($$0, 5); \
	} \
	END { \
		for (i = 1; i <= NR; i++) { \
			if (groups[i]) { \
				printf "\n" GREEN "%s:" RESET "\n", groups[i]; \
			} else if (targets[i]) { \
				printf "  " CYAN "%-*s" RESET " %s\n", target_maxlen, targets[i], descriptions[i]; \
			} \
		} \
	}' $(MAKEFILE_LIST)
