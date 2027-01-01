#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
HOOK="$SCRIPT_DIR/check_tokio_usage.sh"
SRC=crates/adapters/aperiodic/src
CASE_ROOT=""

main() {
  if ! command -v rg &> /dev/null; then
    echo "ERROR: ripgrep is required for tokio usage hook tests" >&2
    echo "       install from: https://github.com/BurntSushi/ripgrep#installation" >&2
    exit 1
  fi

  CASE_ROOT=$(mktemp -d)
  trap 'rm -rf "$CASE_ROOT"' EXIT
  unset RIPGREP_CONFIG_PATH

  check_case split_test_module 0 '#[cfg(test)]\nmod tests;'
  check_case split_test_module_all 0 '#[cfg(all(test, feature = "gateway"))]\nmod tests;'
  check_case multiline 0 '#[cfg(all(\n    test,\n    feature = "gateway"\n))]\nmod tests;'
  check_case commented 0 '#[cfg(all(\n    feature = "gateway", // feature\n    test,\n))]\nmod tests;'
  check_case public 0 '#[cfg(test)]\npub mod tests;' lib.rs tests.rs
  check_case restricted 0 '#[cfg(test)]\npub(crate) mod tests;' data/mod.rs data/tests.rs
  check_case production_module 1 'mod tests;'
  check_case previous_item 1 '#[cfg(test)]\nstatic X: LazyLock<i32> = LazyLock::new(|| {\n    3\n});\nmod tests;'
  check_case nested_test 1 '#[cfg(test)]\nmod nested {\n    mod tests;\n}\nmod tests;'
  check_case nested_production 0 'mod nested {\n    mod tests;\n}\n#[cfg(test)]\nmod tests;'
  check_case redirected 1 '#[cfg(test)]\n#[path = "unit.rs"]\nmod tests;'
  check_case alias 1 '#[path = "data/tests.rs"]\nmod support;\n#[cfg(test)]\nmod tests;'
  check_case relative_alias 1 '#[cfg(test)]\nmod tests;\n#[path = "./data/tests.rs"]\nmod support;'
  check_case gated_alias 0 '#[cfg(test)]\nmod tests;\n#[cfg(test)]\n#[path = "data/tests.rs"]\nmod support;'
  check_case test_alias 0 '#[cfg(test)]\nmod tests;\n#[cfg_attr(test, path = "data/tests.rs")]\nmod support;'
  check_case conditional_alias 1 '#[cfg(test)]\nmod tests;\n#[cfg_attr(\n    feature = "gateway",\n    path = "data/tests.rs"\n)]\nmod support;'
  mkdir -p "$CASE_ROOT/unrelated/$SRC/other"
  : > "$CASE_ROOT/unrelated/$SRC/other/tests.rs"
  check_case unrelated 0 '#[path = "other/tests.rs"]\nmod support;\n#[cfg(test)]\nmod tests;'
  check_case conditional 1 '#[cfg(test)]\nmod tests;\n#[cfg(not(test))]\nmod tests;'
  check_case conditional_path 1 '#[cfg(test)]\nmod tests;\n#[cfg(not(test))]\n#[cfg_attr(feature = "gateway", path = "gateway_tests.rs")]\nmod tests;'

  printf '%s\n' '--path-separator=\x5c' > "$CASE_ROOT/rg.conf"
  export RIPGREP_CONFIG_PATH="$CASE_ROOT/rg.conf"
  check_case windows_test 0 '#[cfg(test)]\nmod tests;'
  check_case windows_production 1 'mod tests;'
}

check_case() {
  local name="$1" expected="$2" declaration="$3"
  local parent="${4:-data.rs}" sibling="${5:-data/tests.rs}"
  local case_dir="$CASE_ROOT/$name"
  local output status=0

  mkdir -p "$case_dir/$SRC/data"
  printf '%b\n' "$declaration" > "$case_dir/$SRC/$parent"
  printf 'fn spawns() {\n    tokio::spawn(async {});\n}\n' > "$case_dir/$SRC/$sibling"

  output=$(cd "$case_dir" && bash "$HOOK" 2>&1) || status=$?
  if [[ "$status" != "$expected" ]]; then
    echo "FAIL: $name: expected exit $expected, received $status" >&2
    echo "$output" >&2
    exit 1
  fi

  if [[ "$expected" == 1 && "$output" != *"$SRC/$sibling:2"* ]]; then
    echo "FAIL: $name: the hook did not report the spawn" >&2
    echo "$output" >&2
    exit 1
  fi

  echo "ok: $name"
}

main
