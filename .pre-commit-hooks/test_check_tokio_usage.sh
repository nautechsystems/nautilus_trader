#!/usr/bin/env bash

set -euo pipefail

if ! command -v rg &> /dev/null; then
  echo "ERROR: ripgrep is required for tokio usage hook tests" >&2
  echo "       install from: https://github.com/BurntSushi/ripgrep#installation" >&2
  exit 1
fi

REPO_ROOT=$(git rev-parse --show-toplevel)
HOOK="$REPO_ROOT/.pre-commit-hooks/check_tokio_usage.sh"

CASE_ROOT=$(mktemp -d)
trap 'rm -rf "$CASE_ROOT"' EXIT

# Writes an adapter module with a split `tests.rs` that spawns on Tokio
create_case() {
  local case_dir="$1"
  local declaration="$2"
  local src="$case_dir/crates/adapters/aperiodic/src"

  mkdir -p "$src/data"
  printf '%b\n' "$declaration" > "$src/data.rs"
  printf 'fn spawns() {\n    tokio::spawn(async {});\n}\n' > "$src/data/tests.rs"
}

expect_pass() {
  local name="$1"
  local declaration="$2"
  local case_dir="$CASE_ROOT/$name"
  local output

  create_case "$case_dir" "$declaration"

  if ! output=$(cd "$case_dir" && bash "$HOOK" 2>&1); then
    echo "FAIL: $name: expected the hook to pass" >&2
    echo "$output" >&2
    exit 1
  fi

  echo "ok: $name"
}

expect_violation() {
  local name="$1"
  local declaration="$2"
  local case_dir="$CASE_ROOT/$name"
  local output

  create_case "$case_dir" "$declaration"

  if output=$(cd "$case_dir" && bash "$HOOK" 2>&1); then
    echo "FAIL: $name: expected the hook to fail" >&2
    exit 1
  fi

  if [[ "$output" != *"crates/adapters/aperiodic/src/data/tests.rs:2"* ]]; then
    echo "FAIL: $name: the hook did not report the spawn" >&2
    echo "$output" >&2
    exit 1
  fi

  echo "ok: $name"
}

expect_pass "split_test_module" '#[cfg(test)]\nmod tests;'
expect_pass "split_test_module_all" '#[cfg(all(test, feature = "gateway"))]\nmod tests;'
expect_violation "production_module" 'mod tests;'
