#!/usr/bin/env bash
# Mock script variables expand when the generated files run.
# shellcheck disable=SC2016

set -euo pipefail

REPO_ROOT=$(git rev-parse --show-toplevel)
CASE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/nautilus-artifact-reuse.XXXXXX")
trap 'rm -rf "$CASE_ROOT"' EXIT

MOCK_BIN="$CASE_ROOT/bin"
UV_LOG="$CASE_ROOT/uv.log"
CARGO_LOG="$CASE_ROOT/cargo.log"
GIT_LOG="$CASE_ROOT/git.log"
MAKE_LOG="$CASE_ROOT/make.log"
RUST_CHECK_LOG="$CASE_ROOT/rust-check.log"
TARGET_DIR="$CASE_ROOT/target"
SOURCE_DIR="$CASE_ROOT/source"
MAKE_BIN=$(command -v make)
GIT_BIN=$(command -v git)

mkdir -p "$MOCK_BIN" "$SOURCE_DIR"
: > "$SOURCE_DIR/input.rs"
: > "$UV_LOG"

printf '%s\n' \
  '#!/usr/bin/env bash' \
  '' \
  'set -euo pipefail' \
  '' \
  'if [ "${1:-}" = "--version" ]; then' \
  '  echo "uv 0.12.3"' \
  '  exit 0' \
  'fi' \
  '' \
  'if [[ "$*" == *"run --no-sync pytest"* ]]; then' \
  '  [[ "${PYTHONWARNDEFAULTENCODING:-}" == 1 ]] || exit 90' \
  '  [[ "${PYTHONWARNINGS:-}" == *error::EncodingWarning,ignore::EncodingWarning:plotly.validator_cache ]] || exit 91' \
  'else' \
  '  [[ -z "${PYTHONWARNDEFAULTENCODING:-}" ]] || exit 92' \
  '  [[ -z "${PYTHONWARNINGS:-}" ]] || exit 93' \
  'fi' \
  '' \
  'printf "%s|stub-profile=%s\n" "$*" "${NAUTILUS_STUB_PROFILE:-}" >> "${UV_LOG:?}"' > "$MOCK_BIN/uv"

printf '%s\n' \
  '#!/usr/bin/env bash' \
  '' \
  'set -euo pipefail' \
  '' \
  'printf "rustflags=%s args=%s\n" "${RUSTFLAGS:-}" "$*" >> "${CARGO_LOG:?}"' \
  'if [ -n "${CARGO_PLATFORM_LOG:-}" ]; then' \
  '  printf "%s\n" "${CARGO_BUILD_TARGET:-}" "${CARGO_TARGET_DIR:-}" "${SDKROOT:-}" "${PYO3_CROSS_PYTHON_VERSION:-}" > "$CARGO_PLATFORM_LOG"' \
  'fi' \
  'if [ -n "${CARGO_WORKERS_LOG:-}" ]; then' \
  '  printf "%s\n" "${NAUTILUS_WORKER_THREADS:-}" > "$CARGO_WORKERS_LOG"' \
  'fi' \
  'exit "${CARGO_EXIT_STATUS:-0}"' > "$MOCK_BIN/cargo"

chmod +x "$MOCK_BIN/uv" "$MOCK_BIN/cargo"

fail() {
  echo "ERROR: $1" >&2
  exit 1
}

run_make() (
  local inputs="$1"
  local input_list_command="printf '%s\\n' $inputs"
  shift

  unset PYTHONWARNDEFAULTENCODING PYTHONWARNINGS

  # Cooldown failure ordering is covered by test-check-cargo-cooldown.bash.
  PATH="$MOCK_BIN:$PATH" \
    UV_LOG="$UV_LOG" \
    make -C "$REPO_ROOT" --no-print-directory -o check-cargo-cooldown \
    TARGET_DIR="$TARGET_DIR" \
    CARGO_CI_PROFILE=nextest \
    PY_STUB_INPUT_LIST_COMMAND="$input_list_command" \
    PYTHON_EXTENSION_PATH="$SOURCE_DIR/_libnautilus.so" \
    "$@" > /dev/null
)

stub_generation_count() {
  grep -Fc "run --no-sync python generate_stubs.py" "$UV_LOG" || true
}

unrelated_output=$(make -C "$REPO_ROOT" -n --no-print-directory \
  'PY_STUB_INPUT_LIST_COMMAND=printf "stub input scan\n" >&2' ruff 2>&1)
[[ "$unrelated_output" != *'stub input scan'* ]] ||
  fail "An unrelated Make target scanned the stub input tree"
relative_stamp_output=$(make -C "$REPO_ROOT" -n --no-print-directory -o check-cargo-cooldown -o sync-python-dev \
  'PY_STUB_INPUT_LIST_COMMAND=printf "stub input scan\n" >&2' TARGET_DIR=./target ./target/.py-stubs.stamp 2>&1)
grep -Fxq 'stub input scan' <<< "$relative_stamp_output" ||
  fail "Invoking the stub stamp through a relative path did not scan its inputs"

source_inputs="$SOURCE_DIR $SOURCE_DIR/input.rs"
run_make "$source_inputs" py-stubs
[[ -f "$TARGET_DIR/.py-stubs.stamp" ]] || fail "Stub generation did not create its stamp"
[[ "$(stub_generation_count)" -eq 1 ]] || fail "Initial stub generation did not run once"
grep -Fq "run --no-sync python generate_stubs.py|stub-profile=nextest" "$UV_LOG" ||
  fail "Stub generation did not use the nextest profile"

run_make "$source_inputs" py-stubs
[[ "$(stub_generation_count)" -eq 1 ]] || fail "Fresh stub inputs triggered regeneration"

sleep 1
touch "$SOURCE_DIR/input.rs"
run_make "$source_inputs" py-stubs
[[ "$(stub_generation_count)" -eq 2 ]] || fail "A changed stub input did not trigger regeneration"

sleep 1
rm "$SOURCE_DIR/input.rs"
run_make "" py-stubs
[[ "$(stub_generation_count)" -eq 3 ]] || fail "A deleted stub input did not trigger regeneration"

: > "$UV_LOG"
python_test_sync="sync --locked --group dev --group test --extra visualization --no-install-project"
run_make "$SOURCE_DIR" UV_SYNC_FLAGS= pytest-collect-fast
grep -Fq "$python_test_sync --inexact" "$UV_LOG" ||
  fail "Fast Python collection did not sync its locked test dependencies additively"
grep -Fq "run --no-sync pytest tests/ --collect-only -q" "$UV_LOG" ||
  fail "Fast Python collection did not collect the test tree"
if grep -Fq "maturin develop" "$UV_LOG"; then
  fail "Fast Python collection rebuilt the extension"
fi

collection_count=$(grep -Fc "run --no-sync pytest tests/ --collect-only -q" "$UV_LOG")
run_make "$SOURCE_DIR" PYTHON_EXTENSION_PATH= pytest-collect-fast
[[ "$(grep -Fc "run --no-sync pytest tests/ --collect-only -q" "$UV_LOG")" -eq "$collection_count" ]] ||
  fail "Fast Python collection ran without an existing extension"
[[ "$(grep -Fc "$python_test_sync" "$UV_LOG")" -eq 1 ]] ||
  fail "Fast Python collection synced dependencies without an existing extension"

: > "$UV_LOG"
run_make "$SOURCE_DIR" -j2 build-debug pytest ty
[[ "$(grep -Fc "run --no-sync maturin develop --profile nextest" "$UV_LOG")" -eq 1 ]] ||
  fail "Combined debug build and Python tests did not build once with the nextest profile"
grep -Fq "$python_test_sync" "$UV_LOG" ||
  fail "Full Python tests did not sync their locked dependencies"
[[ "$(stub_generation_count)" -eq 0 ]] ||
  fail "Full Python tests regenerated stubs"

: > "$UV_LOG"
run_make "$SOURCE_DIR" build-debug UV_SYNC_FLAGS=
grep -Fq "sync --locked --group dev --no-install-project --inexact" "$UV_LOG" ||
  fail "Debug builds did not sync locked development dependencies additively"
[[ "$(stub_generation_count)" -eq 0 ]] ||
  fail "Debug build regenerated stubs"

: > "$UV_LOG"
run_make "$SOURCE_DIR" -j2 build-debug py-stubs pytest
[[ "$(grep -Eo 'generate_stubs\.py|maturin develop' "$UV_LOG")" == $'generate_stubs.py\nmaturin develop' ]] ||
  fail "A combined debug build must generate stubs before compiling the extension"
if [[ "$(grep -Fc 'sync --locked ' "$UV_LOG")" -ne 1 ]] || ! grep -Fq "$python_test_sync" "$UV_LOG"; then
  fail "A combined stub and test run must share one locked test dependency sync"
fi

: > "$UV_LOG"
run_make "$SOURCE_DIR" -j2 UV_SYNC_FLAGS= build-debug sync
if [[ "$(grep -F 'sync --locked ' "$UV_LOG")" != "$python_test_sync|stub-profile=" ]]; then
  fail "An explicit sync combined with a debug build must share one exact dependency sync"
fi

: > "$UV_LOG"
run_make "$SOURCE_DIR" -j2 UV_SYNC_FLAGS= PYTHON_EXTENSION_PATH= pytest-collect-fast build-debug
if [[ "$(grep -F 'sync --locked ' "$UV_LOG")" != "$python_test_sync --inexact|stub-profile=" ]]; then
  fail "Fast collection combined with a cold debug build must share one additive test dependency sync"
fi
if [[ "$(grep -Eo 'maturin develop|pytest tests/ --collect-only' "$UV_LOG")" != $'maturin develop\npytest tests/ --collect-only' ]]; then
  fail "Fast collection did not wait for the requested debug build"
fi

: > "$UV_LOG"
run_make "$SOURCE_DIR" ty
grep -Fq "$python_test_sync" "$UV_LOG" ||
  fail "Standalone type checking did not sync locked example dependencies"

grep -Fq -- "- id: python-test-collection" "$REPO_ROOT/.pre-commit-config.yaml" ||
  fail "Python collection is not registered with pre-commit"
grep -Fq "entry: make pytest-collect-fast" "$REPO_ROOT/.pre-commit-config.yaml" ||
  fail "Pre-commit does not use fast Python collection"

pre_flight_recipe=$(sed -n '/^pre-flight:  /,/^\t\$(call timer_end,Pre-flight)/p' "$REPO_ROOT/Makefile")
[[ "$pre_flight_recipe" == *'check-code-sim'*'cargo-test-sim'*'cargo-test-extras'* ]] ||
  fail "Pre-flight Rust checks do not preserve early DST linting and test order"
[[ "$pre_flight_recipe" == *'pytest-doctest ty'*'pytest-isolated'*'security-audit'* ]] ||
  fail "Pre-flight does not check Python import isolation"
[[ "$pre_flight_recipe" != *'pytest-wheel'* && "$pre_flight_recipe" != *'build-wheel'* ]] ||
  fail "Pre-flight must not build a wheel for validation"
isolated_commands=$(make -C "$REPO_ROOT" -n --no-print-directory UV_SYNC_FLAGS= pytest-isolated)
[[ "$isolated_commands" == *"$python_test_sync --inexact"* ]] ||
  fail "Python isolation did not sync its locked test dependencies additively"
[[ "$isolated_commands" != *"maturin develop"* ]] ||
  fail "Python isolation rebuilt the extension"
combined_isolated_commands=$(make -C "$REPO_ROOT" -n --no-print-directory -o check-cargo-cooldown \
  -j2 UV_SYNC_FLAGS= pytest-isolated build-debug)
if [[ "$(grep -c 'uv sync --locked ' <<< "$combined_isolated_commands")" -ne 1 ]] ||
  [[ "$combined_isolated_commands" != *"$python_test_sync --inexact"* ]]; then
  fail "A debug build combined with Python isolation must share one additive test dependency sync"
fi
[[ "$combined_isolated_commands" == *"maturin develop"*'bash scripts/test-python-isolation.bash'* ]] ||
  fail "Python isolation did not wait for the requested debug build"
docs_commands=$(make -C "$REPO_ROOT" -n --no-print-directory UV_SYNC_FLAGS= docs-python)
[[ "$docs_commands" == *"uv sync --locked --group docs --no-install-project --inexact"* ]] ||
  fail "The Python docs build did not preserve the existing installation"
isolated_existing_commands=$(make -C "$REPO_ROOT" -n --no-print-directory -o sync pytest-isolated)
expected_isolation_heading='printf "\033[0;34m> Checking %s\033[0m\n" "Python package isolation"'
expected_isolation_env='CHECKING_COLOR="\033[0;34m" CHECKING_RESET="\033[0m"'
expected_isolation_command="bash \"$REPO_ROOT/scripts/strip-adapter-env.bash\" bash scripts/test-python-isolation.bash"
[[ "$isolated_existing_commands" == "$expected_isolation_heading"$'\n'"$expected_isolation_env $expected_isolation_command" ]] ||
  fail "Python isolation must only check the existing build with adapter variables unset"
[[ "$pre_flight_recipe" != *'cargo-test-doc'* ]] ||
  fail "Pre-flight still runs Rust doctests"

sdk_dir="$CASE_ROOT/macOS SDK"
mkdir -p "$sdk_dir"
run_macos_check() (
  unset CARGO_BUILD_TARGET SDKROOT PYO3_CROSS_PYTHON_VERSION
  : > "$CARGO_LOG"
  PATH="$MOCK_BIN:$PATH" CARGO_LOG="$CARGO_LOG" CARGO_PLATFORM_LOG="$CASE_ROOT/platform.log" \
    "$MAKE_BIN" -C "$REPO_ROOT" --no-print-directory MAKE="\"$MAKE_BIN\" -o check-cargo-cooldown" \
    TARGET_DIR="$TARGET_DIR" CARGO_TARGET_DIR="$TARGET_DIR" check-all-targets-macos "$@"
)

skip_output=$(run_macos_check HOST_OS=Linux MACOS_SDKROOT=)
[[ "$skip_output" == *'Set MACOS_SDKROOT to enable it on Linux.'* && ! -s "$CARGO_LOG" ]] ||
  fail "An unconfigured Linux host did not report the macOS check skip"
if run_macos_check HOST_OS=Linux "MACOS_SDKROOT=$CASE_ROOT/missing-sdk" > /dev/null 2>&1; then
  fail "The macOS check accepted a missing configured SDK"
fi
[[ ! -s "$CARGO_LOG" ]] || fail "A missing configured SDK reached Cargo"

run_macos_check HOST_OS=Linux "MACOS_SDKROOT=$sdk_dir" \
  CARGO_BUILD_TARGET=host-tuple "SDKROOT=$CASE_ROOT/host-sdk" PYO3_CROSS_PYTHON_VERSION=3.15 > /dev/null
printf '%s\n' aarch64-apple-darwin "$TARGET_DIR/macos" "$sdk_dir" 3.13 > "$CASE_ROOT/expected-platform.log"
cmp -s "$CASE_ROOT/platform.log" "$CASE_ROOT/expected-platform.log" ||
  fail "The Linux macOS check did not use the isolated target, SDK, and Python configuration"
grep -Fq 'args=clippy --locked --workspace --all-targets' "$CARGO_LOG" ||
  fail "The macOS check did not lint all workspace targets"
if CARGO_EXIT_STATUS=17 run_macos_check HOST_OS=Linux "MACOS_SDKROOT=$sdk_dir" > /dev/null 2>&1; then
  fail "The macOS check did not propagate a Clippy failure"
fi
grep -Fq 'args=clippy --locked --workspace --all-targets' "$CARGO_LOG" ||
  fail "The macOS failure test did not reach Clippy"

run_macos_check HOST_OS=Darwin MACOS_SDKROOT= CARGO_BUILD_TARGET=x86_64-unknown-linux-gnu \
  SDKROOT= PYO3_CROSS_PYTHON_VERSION= > /dev/null
printf '%s\n' host-tuple "$TARGET_DIR/macos" '' '' > "$CASE_ROOT/expected-platform.log"
cmp -s "$CASE_ROOT/platform.log" "$CASE_ROOT/expected-platform.log" ||
  fail "The native macOS check did not use the isolated cache with the host configuration"

for workflow in build.yml test.yml; do
  if grep -Fq 'make cargo-test-doc' "$REPO_ROOT/.github/workflows/$workflow"; then
    fail "Regular CI still runs Rust doctests: $workflow"
  fi
done

nightly_doctest_job=$(awk '
  /^  rust-doctests:/ {
    capture = 1
  }
  capture && /^  [[:alnum:]_-]+:/ && !/^  rust-doctests:/ {
    exit
  }
  capture {
    print
  }
' "$REPO_ROOT/.github/workflows/nightly-tests.yml")
[[ -n "$nightly_doctest_job" ]] || fail "Nightly tests do not define a Rust doctest job"
[[ "$nightly_doctest_job" == *$'        python-version:\n          - "3.13"\n          - "3.14"\n          - "3.15"'* ]] ||
  fail "Nightly Rust doctests do not cover Python 3.13, 3.14, and 3.15"
[[ "$nightly_doctest_job" == *'make cargo-test-doc'* ]] ||
  fail "Nightly tests do not run Rust doctests"
[[ "$nightly_doctest_job" == *'EXTRA_FEATURES="hypersync,nautilus-common/sbe,nautilus-infrastructure/postgres"'* ]] ||
  fail "Nightly Rust doctests do not preserve the CI feature set"

run_workspace_tests() (
  unset MAKEFLAGS MFLAGS
  PATH="$MOCK_BIN:$PATH" CARGO_LOG="$CARGO_LOG" CARGO_WORKERS_LOG="$CASE_ROOT/workers.log" \
    "$MAKE_BIN" -C "$REPO_ROOT" --no-print-directory -o check-cargo-cooldown -o check-nextest-installed \
    "$@" cargo-test > /dev/null && cat "$CASE_ROOT/workers.log"
)

(
  unset NAUTILUS_WORKER_THREADS
  [[ "$(run_workspace_tests)" == 2 ]] || fail "Workspace tests did not cap the Nautilus runtime workers"
  [[ "$(NAUTILUS_WORKER_THREADS=3 run_workspace_tests)" == 3 ]] ||
    fail "Workspace tests ignored the environment's Nautilus worker count"
  [[ "$(run_workspace_tests NAUTILUS_WORKER_THREADS=4)" == 4 ]] ||
    fail "Workspace tests ignored the Make override for the Nautilus worker count"
)

: > "$CARGO_LOG"
# Cargo ignores target rustflags when the caller exports RUSTFLAGS
PATH="$MOCK_BIN:$PATH" \
  CARGO_LOG="$CARGO_LOG" \
  RUSTFLAGS='-C debuginfo=0' \
  "$MAKE_BIN" -C "$REPO_ROOT" --no-print-directory -o check-cargo-cooldown \
  CARGO_CI_PROFILE=nextest \
  NEXTEST_PROFILE=ci \
  cargo-test-sim > "$CASE_ROOT/sim.log"
expected_sim_headings=$(printf '\033[0;34m> Checking %s\033[0m\n' \
  'Rust DST tests' 'Rust adapter DST integration tests' 'Rust high-precision DST tests')
[[ "$(grep -F '> Checking ' "$CASE_ROOT/sim.log")" == "$expected_sim_headings" ]] ||
  fail "DST tests did not report progress for each simulation leg"
[[ "$(grep -Fc 'args=nextest run ' "$CARGO_LOG")" -eq 3 ]] ||
  fail "DST smoke tests did not use three feature-coherent nextest runs"
if grep -Eq 'args=build( |$)' "$CARGO_LOG"; then
  fail "DST smoke tests used a redundant Cargo build"
fi
[[ "$(grep -Ec '^rustflags=--cfg madsim( |$)' "$CARGO_LOG")" -eq "$(wc -l < "$CARGO_LOG")" ]] ||
  fail "DST smoke tests did not prepend the madsim cfg to inherited RUSTFLAGS"
expected_sim_packages='-p nautilus-common -p nautilus-core -p nautilus-event-store'
expected_sim_packages+=' -p nautilus-network -p nautilus-execution -p nautilus-live -p nautilus-aperiodic -p nautilus-gridnews'
standard_sim_command=$(grep -F \
  "rustflags=--cfg madsim -Dwarnings -C debuginfo=0 args=nextest run --locked $expected_sim_packages --lib --tests --features simulation" \
  "$CARGO_LOG") || fail "Standard-precision DST tests did not compile the full package scope together"
[[ "$standard_sim_command" == *'package(nautilus-gridnews)'* ]] ||
  fail "Standard-precision DST tests did not select GridNews"
grep -Fq \
  'rustflags=--cfg madsim -Dwarnings -C debuginfo=0 args=nextest run --locked -p nautilus-okx -p nautilus-coinapi -p nautilus-derive -p nautilus-finfeed -p nautilus-kalshi -p nautilus-lighter --lib --test integration --no-default-features --features simulation' \
  "$CARGO_LOG" || fail "Adapter DST tests did not use a standard-precision simulation build"
grep -Fq \
  'rustflags=--cfg madsim -Dwarnings -C debuginfo=0 args=nextest run --locked -p nautilus-common -p nautilus-execution --lib --tests --features simulation,high-precision' \
  "$CARGO_LOG" || fail "High-precision DST tests did not share one feature-coherent build"

# The clippy lane fails silently without the cfg: madsim-gated code compiles out
# and clippy exits 0 on the remaining paths, so pin its rustflags the same way.
: > "$CARGO_LOG"
PATH="$MOCK_BIN:$PATH" \
  CARGO_LOG="$CARGO_LOG" \
  RUSTFLAGS='-C debuginfo=0' \
  "$MAKE_BIN" -C "$REPO_ROOT" --no-print-directory -o check-cargo-cooldown \
  check-code-sim > /dev/null
[[ "$(grep -Fc 'args=clippy ' "$CARGO_LOG")" -eq 2 ]] ||
  fail "DST clippy did not run both simulation legs"
[[ "$(grep -Ec '^rustflags=--cfg madsim( |$)' "$CARGO_LOG")" -eq "$(wc -l < "$CARGO_LOG")" ]] ||
  fail "DST clippy did not prepend the madsim cfg to inherited RUSTFLAGS"
grep -Fq \
  "rustflags=--cfg madsim -Dwarnings -C debuginfo=0 args=clippy --locked $expected_sim_packages --lib --tests --features simulation --profile nextest -- -D warnings" \
  "$CARGO_LOG" || fail "Standard-precision DST clippy did not lint the full package scope together"
grep -Fq \
  'rustflags=--cfg madsim -Dwarnings -C debuginfo=0 args=clippy --locked -p nautilus-okx -p nautilus-coinapi -p nautilus-derive -p nautilus-finfeed -p nautilus-kalshi -p nautilus-lighter --lib --tests --no-default-features --features simulation --profile nextest -- -D warnings' \
  "$CARGO_LOG" || fail "Adapter DST clippy did not use a standard-precision simulation build"

printf '%s\n' \
  '#!/usr/bin/env bash' \
  '' \
  'set -euo pipefail' \
  '' \
  'if [ "${1:-}" = "ls-files" ]; then' \
  '  exec "${GIT_BIN:?}" "$@"' \
  'fi' \
  '' \
  'if [ "${1:-}" = "diff" ]; then' \
  '  if [ -n "${GIT_CHANGED_FILES:-}" ]; then' \
  '    printf "%s\n" "$GIT_CHANGED_FILES"' \
  '  fi' \
  '  exit 0' \
  'fi' \
  '' \
  'echo "Unexpected git command: $*" >&2' \
  'exit 1' > "$MOCK_BIN/git"
chmod +x "$MOCK_BIN/git"

run_changed_script() {
  local script="$1"
  local changed_files="$2"

  : > "$CARGO_LOG"
  : > "$RUST_CHECK_LOG"
  PATH="$MOCK_BIN:$PATH" \
    CARGO_CI_PROFILE=nextest \
    CARGO_LOG="$CARGO_LOG" \
    GIT_BIN="$GIT_BIN" \
    GIT_CHANGED_FILES="$changed_files" \
    CHANGED_BASE_SHA='' \
    bash "$REPO_ROOT/scripts/$script" > "$RUST_CHECK_LOG"
}

# Both hooks and the Makefile gates read one feature definition, so assert against
# it rather than a copy that can drift out from under them.
BASE_FEATURES=$(bash "$REPO_ROOT/scripts/cargo-features.bash")

run_changed_script clippy-changed.sh ""
grep -Fq \
  "clippy --locked --workspace --lib --bins --tests --features $BASE_FEATURES --profile nextest -- -D warnings" \
  "$CARGO_LOG" || fail "Clippy features do not match the shared feature set"

run_changed_script doc-changed.sh ""
grep -Fq \
  "doc --locked --workspace --no-deps --quiet --features $BASE_FEATURES --profile nextest" \
  "$CARGO_LOG" || fail "Cargo doc clean-checkout fallback did not cover the workspace"

# The shared feature definition changes every crate's feature graph, so a change
# to it alone must force a full workspace run rather than be filtered out.
run_changed_script clippy-changed.sh "scripts/cargo-features.bash"
grep -Fq \
  "clippy --locked --workspace --lib --bins --tests --features $BASE_FEATURES --profile nextest -- -D warnings" \
  "$CARGO_LOG" || fail "Shared feature change did not force a full workspace Clippy run"

run_changed_script doc-changed.sh "scripts/cargo-features.bash"
grep -Fq \
  "doc --locked --workspace --no-deps --quiet --features $BASE_FEATURES --profile nextest" \
  "$CARGO_LOG" || fail "Shared feature change did not force a full workspace doc run"

# The harness mock git discards pathspecs and pins CHANGED_BASE_SHA empty, so it
# cannot reach the "$base"..HEAD pathspec that decides the CI path. Drive that
# branch against a real repository with only cargo mocked.
CARGO_ONLY_BIN="$CASE_ROOT/cargo-only-bin"
mkdir -p "$CARGO_ONLY_BIN"
cp "$MOCK_BIN/cargo" "$CARGO_ONLY_BIN/cargo"

real_git_repo() {
  local repo="$CASE_ROOT/$1"

  mkdir -p "$repo/scripts" "$repo/crates/core/src"
  git -c init.defaultBranch=develop init -q "$repo"
  git -C "$repo" config user.email "script-tests@example.com"
  git -C "$repo" config user.name "Script Tests"
  git -C "$repo" config commit.gpgsign false
  cp "$REPO_ROOT/scripts/cargo-features.bash" "$repo/scripts/"
  cp "$REPO_ROOT/scripts/clippy-changed.sh" "$REPO_ROOT/scripts/doc-changed.sh" "$repo/scripts/"
  cp "$REPO_ROOT/scripts/update-clippy-allowances.py" "$repo/scripts/"
  cp "$REPO_ROOT/Cargo.toml" "$repo/"
  printf '%s\n' 'pub fn run() {}' > "$repo/crates/core/src/lib.rs"
  git -C "$repo" add -A
  git -C "$repo" commit -qm "Base state"
  printf '%s' "$repo"
}

run_against_real_git() {
  local repo="$1"
  local script="$2"
  local base="$3"

  : > "$CARGO_LOG"
  (
    cd "$repo" &&
      PATH="$CARGO_ONLY_BIN:$PATH" \
        CARGO_CI_PROFILE=nextest \
        CARGO_LOG="$CARGO_LOG" \
        CHANGED_BASE_SHA="$base" \
        bash "scripts/$script"
  ) > "$RUST_CHECK_LOG" 2>&1 || true
}

pre_commit_job=$(awk '
  /^  pre-commit:/ { capture = 1 }
  capture && /^  [[:alnum:]_-]+:/ && !/^  pre-commit:/ { exit }
  capture { print }
' "$REPO_ROOT/.github/workflows/build.yml")
[[ "$pre_commit_job" == *"if: github.event_name == 'push' && github.ref == 'refs/heads/test-pre-commit'"$'\n        run: bash scripts/ci/set-pre-commit-base.bash'* ]] ||
  fail "Pre-commit preview does not resolve its develop base in the workflow"

preview_repo=$(real_git_repo "pre-commit-preview")
preview_base=$(git -C "$preview_repo" rev-parse HEAD)
git -C "$preview_repo" update-ref refs/remotes/origin/develop "$preview_base"
printf '%s\n' 'pub fn added() {}' >> "$preview_repo/crates/core/src/lib.rs"
git -C "$preview_repo" commit -aqm "Pending develop change"
preview_env="$CASE_ROOT/preview.env"
(
  cd "$preview_repo"
  GITHUB_ENV="$preview_env" bash "$REPO_ROOT/scripts/ci/set-pre-commit-base.bash"
) > /dev/null
[[ "$(cat "$preview_env")" == "CHANGED_BASE_SHA=$preview_base" ]] ||
  fail "Preview did not select the develop tip"
for script in clippy-changed.sh doc-changed.sh; do
  run_against_real_git "$preview_repo" "$script" "$preview_base"
  cp "$CARGO_LOG" "$CASE_ROOT/develop-command"
  run_against_real_git "$preview_repo" "$script" "$(cut -d= -f2 "$preview_env")"
  cmp -s "$CARGO_LOG" "$CASE_ROOT/develop-command" ||
    fail "Preview and develop selected different Cargo commands: $script"
  grep -Fq -- '-p nautilus-core' "$CARGO_LOG" ||
    fail "Preview did not exercise changed-package selection: $script"
done

git -C "$preview_repo" update-ref refs/remotes/origin/develop "$(git -C "$preview_repo" rev-parse HEAD)"
git -C "$preview_repo" checkout -q --detach "$preview_base"
: > "$preview_env"
if (cd "$preview_repo" && GITHUB_ENV="$preview_env" bash "$REPO_ROOT/scripts/ci/set-pre-commit-base.bash") > "$CASE_ROOT/stale-preview.log" 2>&1; then
  fail "Preview accepted a candidate missing develop commits"
fi
[[ ! -s "$preview_env" ]] || fail "Stale preview exported a comparison base"
grep -Fq 'must contain origin/develop' "$CASE_ROOT/stale-preview.log" ||
  fail "Stale preview did not explain the required update"

feature_repo=$(real_git_repo "feature-only")
feature_base=$(git -C "$feature_repo" rev-parse HEAD)
printf '%s\n' '# widen the shared set' >> "$feature_repo/scripts/cargo-features.bash"
git -C "$feature_repo" commit -aqm "Change the shared feature set"
for script in clippy-changed.sh doc-changed.sh; do
  run_against_real_git "$feature_repo" "$script" "$feature_base"
  grep -Fq -- "--workspace" "$CARGO_LOG" ||
    fail "Feature-only change did not reach a full workspace run through CHANGED_BASE_SHA: $script"
done

# A feature change alongside one crate must still widen to the workspace rather
# than scope to that crate.
mixed_repo=$(real_git_repo "feature-and-crate")
mixed_base=$(git -C "$mixed_repo" rev-parse HEAD)
printf '%s\n' '# widen the shared set' >> "$mixed_repo/scripts/cargo-features.bash"
printf '%s\n' 'pub fn added() {}' >> "$mixed_repo/crates/core/src/lib.rs"
git -C "$mixed_repo" commit -aqm "Change the feature set and one crate"
for script in clippy-changed.sh doc-changed.sh; do
  run_against_real_git "$mixed_repo" "$script" "$mixed_base"
  grep -Fq -- "--workspace" "$CARGO_LOG" ||
    fail "Feature change with a crate change did not widen to the workspace: $script"
done

# A command substitution inside a here-string does not trip errexit, so a missing
# or empty feature definition must be rejected explicitly rather than reaching
# cargo as an empty feature list.
missing_repo=$(real_git_repo "missing-feature-script")
missing_base=$(git -C "$missing_repo" rev-parse HEAD)
printf '%s\n' 'pub fn added() {}' >> "$missing_repo/crates/core/src/lib.rs"
git -C "$missing_repo" commit -aqm "Touch a crate"
rm "$missing_repo/scripts/cargo-features.bash"
for script in clippy-changed.sh doc-changed.sh; do
  run_against_real_git "$missing_repo" "$script" "$missing_base"
  [[ ! -s "$CARGO_LOG" ]] || fail "Missing feature definition still invoked cargo: $script"
done

empty_repo=$(real_git_repo "empty-feature-script")
empty_base=$(git -C "$empty_repo" rev-parse HEAD)
printf '%s\n' 'pub fn added() {}' >> "$empty_repo/crates/core/src/lib.rs"
git -C "$empty_repo" commit -aqm "Touch a crate"
printf '%s\n' '#!/usr/bin/env bash' 'exit 0' > "$empty_repo/scripts/cargo-features.bash"
for script in clippy-changed.sh doc-changed.sh; do
  run_against_real_git "$empty_repo" "$script" "$empty_base"
  [[ ! -s "$CARGO_LOG" ]] || fail "Empty feature definition still invoked cargo: $script"
done

grep -Fq '            crates/network/.*\.rs|' "$REPO_ROOT/.pre-commit-config.yaml" ||
  fail "Non-Linux network Clippy hook does not select Rust source"
grep -Fq '            crates/network/Cargo\.toml|' "$REPO_ROOT/.pre-commit-config.yaml" ||
  fail "Non-Linux network Clippy hook is not limited to Rust build inputs"

for config in \
  .config/nextest.toml \
  .cargo/audit.toml \
  .nautilus-engineering/tools.toml \
  deny.toml \
  tools.toml \
  crates/model/cbindgen.toml; do
  run_changed_script clippy-changed.sh "$config"
  [[ ! -s "$CARGO_LOG" ]] || fail "Non-build TOML triggered Clippy: $config"
  grep -Fq "No Rust build inputs detected; skipping clippy" "$RUST_CHECK_LOG" ||
    fail "Clippy did not report its non-build TOML skip: $config"

  run_changed_script doc-changed.sh "$config"
  [[ ! -s "$CARGO_LOG" ]] || fail "Non-build TOML triggered Cargo doc: $config"
  grep -Fq "No Rust build inputs detected; skipping cargo doc" "$RUST_CHECK_LOG" ||
    fail "Cargo doc did not report its non-build TOML skip: $config"
done

run_changed_script clippy-changed.sh "python/pyproject.toml"
grep -Fq "clippy --locked --workspace" "$CARGO_LOG" ||
  fail "Python manifest did not trigger workspace Clippy"

run_changed_script doc-changed.sh "python/pyproject.toml"
grep -Fq "doc --locked --workspace" "$CARGO_LOG" ||
  fail "Python manifest did not trigger workspace Cargo doc"

mixed_rust_inputs=$(printf '%s\n' "python/pyproject.toml" "crates/model/src/lib.rs")

run_changed_script clippy-changed.sh "$mixed_rust_inputs"
grep -Fq \
  "clippy --locked -p nautilus-model --lib --bins --tests --profile nextest -- -D warnings" \
  "$CARGO_LOG" || fail "Python manifest escalated crate-scoped Clippy"

run_changed_script doc-changed.sh "$mixed_rust_inputs"
grep -Fq \
  "doc --locked -p nautilus-model --no-deps --quiet --profile nextest" \
  "$CARGO_LOG" || fail "Python manifest escalated crate-scoped Cargo doc"

run_changed_script clippy-changed.sh "crates/model/src/lib.rs"
grep -Fq \
  "clippy --locked -p nautilus-model --lib --bins --tests --profile nextest -- -D warnings" \
  "$CARGO_LOG" || fail "Crate Rust change did not select its Clippy package"

run_changed_script doc-changed.sh "crates/model/src/lib.rs"
grep -Fq \
  "doc --locked -p nautilus-model --no-deps --quiet --profile nextest" \
  "$CARGO_LOG" || fail "Crate Rust change did not select its Cargo doc package"

# Blockchain enables DeFi through dependencies without a local feature of that name
blockchain_inputs=$(printf '%s\n' "crates/adapters/blockchain/src/lib.rs" "crates/adapters/betfair/src/lib.rs")
run_changed_script clippy-changed.sh "$blockchain_inputs"
grep -Fq \
  "clippy --locked -p nautilus-blockchain -p nautilus-betfair -p nautilus-backtest -p nautilus-live --lib --bins --tests --features defi --profile nextest -- -D warnings" \
  "$CARGO_LOG" || fail "Blockchain dependency features did not enable DeFi in backtest and live"

run_changed_script clippy-changed.sh "Cargo.lock"
grep -Fq "clippy --locked --workspace" "$CARGO_LOG" || fail "Cargo.lock did not trigger workspace Clippy"

run_changed_script doc-changed.sh "Cargo.lock"
grep -Fq "doc --locked --workspace" "$CARGO_LOG" || fail "Cargo.lock did not trigger workspace Cargo doc"

run_changed_script clippy-changed.sh "clippy.toml"
grep -Fq "clippy --locked --workspace" "$CARGO_LOG" || fail "Clippy config did not trigger workspace Clippy"

run_changed_script doc-changed.sh "clippy.toml"
[[ ! -s "$CARGO_LOG" ]] || fail "Clippy config triggered Cargo doc"

printf '%s\n' \
  '#!/usr/bin/env bash' \
  '' \
  'set -euo pipefail' \
  '' \
  'printf "%s\n" "$*" >> "${GIT_LOG:?}"' \
  'if [ "${1:-}" = "rev-parse" ]; then' \
  '  echo develop' \
  '  exit 0' \
  'fi' \
  'if [ "${1:-}" = "ls-files" ]; then' \
  '  echo .github/workflows/mock.yml' \
  '  exit 0' \
  'fi' \
  'if [ "${1:-}" != "diff" ]; then' \
  '  echo "Unexpected git command: $*" >&2' \
  '  exit 1' \
  'fi' \
  'if [ "${POSTGRES_INPUT_CHANGED:?}" = "true" ]; then' \
  '  exit 1' \
  'fi' \
  'exit 0' > "$MOCK_BIN/git"

printf '%s\n' \
  '#!/usr/bin/env bash' \
  '' \
  'set -euo pipefail' \
  '' \
  '[[ -z "${GITHUB_TOKEN:-}${GH_TOKEN:-}" ]] || exit 1' \
  '[[ "${MAKEFLAGS:-}" != *GITHUB_TOKEN* && "${MAKEFLAGS:-}" != *GH_TOKEN* ]] || exit 1' \
  'printf "%s\n" "$*" >> "${MAKE_LOG:?}"' \
  'if [ -n "${MAKE_FAIL_TARGET:-}" ] && [ "${2:-}" = "$MAKE_FAIL_TARGET" ]; then' \
  '  exit 17' \
  'fi' > "$MOCK_BIN/make"
chmod +x "$MOCK_BIN/git" "$MOCK_BIN/make"

script_test_bin="$CASE_ROOT/script-test-bin"
script_test_log="$CASE_ROOT/script-test.log"
mkdir -p "$script_test_bin"
cat > "$script_test_bin/bash" << 'SCRIPT_TEST'
#!/bin/sh
script=${1:-}
if [ "$script" = '-B' ]; then
  script=${2:-}
fi
case "$script" in
  scripts/ci/check-github-action-shas.sh)
    if [ -n "${BASH_ENV:-}" ] || printenv SHELLOPTS > /dev/null; then
      exit 1
    fi
    [ "$2" = .github/workflows/mock.yml ] || exit 1
    [ "${GITHUB_TOKEN:-}" = "${EXPECTED_PIN_TOKEN:?}" ] || exit 1
    printf '%s\n' "$script" >> "$MAKE_LOG"
    [ "$MAKE_FAIL_TARGET" != check-github-action-pins ]
    ;;
  .pre-commit-hooks/test_* | scripts/test-* | scripts/ci/test-* | scripts/ci/test_* | scripts/ci/check_test_network.py)
    if [ -n "$SCRIPT_TEST_RELEASE" ] && [ "$script" = .pre-commit-hooks/test_check_cargo_conventions.sh ]; then
      attempts=0
      until [ -f "$SCRIPT_TEST_RELEASE" ]; do
        [ "$attempts" -lt 150 ] || exit 1
        attempts=$((attempts + 1))
        sleep 0.1
      done
    fi
    printf '%s\n' "$script" >> "$SCRIPT_TEST_LOG"
    printf 'Mock script-test output: %s\n' "$script"
    [ "$script" != "$FAIL_SCRIPT" ]
    ;;
  *)
    if [ "${0##*/}" = python3 ]; then
      exec "$REAL_PYTHON" "$@"
    fi
    exec "$REAL_BASH" "$@"
    ;;
esac
SCRIPT_TEST
cp "$script_test_bin/bash" "$script_test_bin/python3"
chmod +x "$script_test_bin/bash" "$script_test_bin/python3"
real_bash=$(command -v bash)
real_python=$(command -v python3)

run_quiet_script_tests() (
  : > "$script_test_log"
  unset MAKEFLAGS MFLAGS
  PATH="$script_test_bin:$PATH" REAL_BASH="$real_bash" REAL_PYTHON="$real_python" \
    SCRIPT_TEST_LOG="$script_test_log" FAIL_SCRIPT="${1:-}" SCRIPT_TEST_RELEASE="${2:-}" \
    "$MAKE_BIN" -C "$REPO_ROOT" --no-print-directory test-scripts-quiet 2>&1
)

script_test_heading=$'\033[0;34m> Checking repository scripts\033[0m'
script_test_output=$(run_quiet_script_tests)
expected_dots=$(sed 's/.*/./' "$script_test_log" | tr -d '\n')
[[ "$expected_dots" == ...* && "$script_test_output" == *"$script_test_heading"$'\n'"$expected_dots" ]] ||
  fail "Quiet script tests did not print one dot per check on a separate line"

script_test_release="$CASE_ROOT/script-test.release"
{
  first_dot=
  if IFS= read -r -t 10 heading && [[ "$heading" == "$script_test_heading" ]]; then
    IFS= read -r -n 1 -t 10 first_dot || first_dot=
  fi
  : > "$script_test_release"
  cat > /dev/null
  [[ "$first_dot" == . ]] || fail "The first dot was not visible while a later script waited"
} < <(run_quiet_script_tests '' "$script_test_release")

fail_script=.pre-commit-hooks/test_check_cargo_conventions.sh
if script_test_output=$(run_quiet_script_tests "$fail_script"); then
  fail "Quiet script tests did not propagate failure"
fi
expected_dots=$(awk -v fail_script="$fail_script" '$0 == fail_script { exit } { printf "." }' "$script_test_log")
[[ "$script_test_output" == *"$script_test_heading"$'\n'"$expected_dots"$'\n'*"Mock script-test output: $fail_script"* ]] ||
  fail "Quiet script tests did not finish the progress line before displaying a failure"

unset GITHUB_TOKEN GH_TOKEN
cat > "$MOCK_BIN/gh" << 'GH'
#!/usr/bin/env bash
printf 'gh %s\n' "$*" >> "${MAKE_LOG:?}"
printf '%s\n' "${MOCK_GH_TOKEN:-}"
exit "${MOCK_GH_STATUS:-0}"
GH
chmod +x "$MOCK_BIN/gh"

run_pre_flight() {
  : > "$MAKE_LOG"
  PATH="$script_test_bin:$MOCK_BIN:$PATH" REAL_BASH="$real_bash" REAL_PYTHON="$real_python" GIT_LOG="$GIT_LOG" \
    MAKE_LOG="$MAKE_LOG" MAKE_FAIL_TARGET="${2:-}" \
    env BASH_ENV=/dev/null SHELLOPTS=xtrace "$MAKE_BIN" -C "$REPO_ROOT" --no-print-directory SHELL="$real_bash" \
    MAKE="$MOCK_BIN/make" HOST_OS="$1" "${@:3}" pre-flight-steps > "$CASE_ROOT/pre-flight.log" 2>&1
}

pre_flight_lint_steps() {
  sed -n '/^--no-print-directory check-all-targets /,/^--no-print-directory check-code-sim$/p' \
    "$MAKE_LOG" | awk '{print $2}'
}

pin_check='scripts/ci/check-github-action-shas.sh'
token_lookup='gh auth token --hostname github.com'
run_pre_flight Linux '' -n
if grep -Fq "$token_lookup" "$MAKE_LOG"; then
  fail "A Make dry run requested the stored GitHub token"
fi
GITHUB_TOKEN=explicit GH_TOKEN=alternate EXPECTED_PIN_TOKEN=explicit run_pre_flight Linux
[[ "$(head -n 1 "$MAKE_LOG")" == "$pin_check" ]] || fail "Pre-flight did not prefer GITHUB_TOKEN"
EXPECTED_PIN_TOKEN=alternate run_pre_flight Linux '' GH_TOKEN=alternate
[[ "$(head -n 1 "$MAKE_LOG")" == "$pin_check" ]] || fail "Pre-flight did not use GH_TOKEN"
MOCK_GH_TOKEN=stored-for-pins EXPECTED_PIN_TOKEN=stored-for-pins run_pre_flight Linux '' GITHUB_TOKEN=
[[ "$(head -n 2 "$MAKE_LOG")" == "$token_lookup"$'\n'"$pin_check" ]] ||
  fail "Pre-flight did not use the github.com login"
if grep -Fq 'stored-for-pins' "$CASE_ROOT/pre-flight.log"; then
  fail "Pre-flight printed the GitHub token under shell tracing"
fi

MOCK_GH_TOKEN=discarded MOCK_GH_STATUS=1 run_pre_flight Linux
[[ "$(head -n 2 "$MAKE_LOG")" == "$token_lookup"$'\n--no-print-directory sync' ]] ||
  fail "Pre-flight did not fall back after a failed token lookup"
run_pre_flight Linux
[[ "$(head -n 2 "$MAKE_LOG")" == "$token_lookup"$'\n--no-print-directory sync' ]] ||
  fail "Pre-flight did not skip the pin check without a token"
grep -Fxq -- '--no-print-directory check-jiff-features' "$MAKE_LOG" ||
  fail "Pre-flight did not check the workspace's resolved Jiff features"
expected_python_steps=$(
  cat << 'PYTHON_STEPS'
--no-print-directory -o sync-python-dev py-stubs
--no-print-directory check-generated-drift
--no-print-directory -o sync-python-dev build-debug
--no-print-directory -o build-debug pytest
--no-print-directory -o build-debug pytest-doctest ty
--no-print-directory -o sync pytest-isolated
PYTHON_STEPS
)
[[ "$(grep -E 'py-stubs|check-generated-drift|build-debug|pytest' "$MAKE_LOG")" == "$expected_python_steps" ]] ||
  fail "Pre-flight must check generated files and reuse its debug extension for Python checks"
[[ "$(pre_flight_lint_steps)" == $'check-all-targets\nruff\ncheck-all-targets-macos\ncheck-code-sim' ]] ||
  fail "Linux pre-flight does not run the host and macOS checks in order before DST linting"
if grep -Fxq -- '--no-print-directory check-cargo-cooldown' "$MAKE_LOG"; then
  fail "Pre-flight repeated the host Clippy cooldown prerequisite"
fi
grep -Fxq -- '--no-print-directory check-all-targets CARGO_BUILD_TARGET=host-tuple EXTRA_FEATURES=hypersync,nautilus-common/sbe' "$MAKE_LOG" ||
  fail "Pre-flight did not check all host targets with HyperSync and SBE"

run_pre_flight Darwin
[[ "$(pre_flight_lint_steps)" == $'check-all-targets\nruff\ncheck-code-sim' ]] ||
  fail "macOS pre-flight did not run a single native all-targets check before DST linting"

if MOCK_GH_TOKEN=stored EXPECTED_PIN_TOKEN=stored run_pre_flight Linux check-github-action-pins; then
  fail "Pre-flight did not propagate the pin check failure"
fi
[[ "$(tail -n 1 "$MAKE_LOG")" == "$pin_check" ]] || fail "Pre-flight did not stop at the pin check"

for target in check-jiff-features check-all-targets ruff check-all-targets-macos; do
  pre_flight_status=0
  run_pre_flight Linux "$target" || pre_flight_status=$?
  [[ "$pre_flight_status" -eq 2 ]] || fail "Pre-flight did not propagate the $target failure"
  last_target=$(tail -n 1 "$MAKE_LOG" | awk '{print $2}')
  [[ "$last_target" == "$target" ]] || fail "Pre-flight did not stop at $target"
done

: > "$GIT_LOG"
: > "$MAKE_LOG"
PATH="$MOCK_BIN:$PATH" \
  GIT_LOG="$GIT_LOG" \
  MAKE_LOG="$MAKE_LOG" \
  POSTGRES_INPUT_CHANGED=false \
  "$MAKE_BIN" -C "$REPO_ROOT" --no-print-directory -o check-cargo-cooldown \
  MAKE="$MOCK_BIN/make" cargo-test-postgres-changed > /dev/null
[[ ! -s "$MAKE_LOG" ]] || fail "PostgreSQL bootstrap tests ran without related changes"
grep -Fq \
  "diff --cached --quiet -- schema/sql crates/infrastructure/src/sql/pg.rs crates/infrastructure/tests/integration/test_cache_database_postgres.rs crates/cli/src/database crates/cli/src/bin/cli.rs crates/cli/src/lib.rs crates/cli/src/opt.rs scripts/ci/test-postgres-bootstrap.bash" \
  "$GIT_LOG" || fail "PostgreSQL bootstrap change detection does not cover its inputs"

PATH="$MOCK_BIN:$PATH" \
  GIT_LOG="$GIT_LOG" \
  MAKE_LOG="$MAKE_LOG" \
  POSTGRES_INPUT_CHANGED=true \
  "$MAKE_BIN" -C "$REPO_ROOT" --no-print-directory -o check-cargo-cooldown \
  MAKE="$MOCK_BIN/make" cargo-test-postgres-changed > /dev/null
grep -Fxq -- "--no-print-directory cargo-test-postgres-ci" "$MAKE_LOG" ||
  fail "Related changes did not trigger PostgreSQL bootstrap tests"

echo "Build artifact reuse script tests passed"
