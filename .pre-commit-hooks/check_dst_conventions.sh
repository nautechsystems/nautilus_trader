#!/usr/bin/env bash
# Enforces deterministic simulation testing (DST) path bans in the in-scope crates.
#
# Rules (production paths are selected separately for each rule):
#   1. No direct std::time::Instant::now(), std::time::SystemTime::now(),
#      jiff::Timestamp::now(), or jiff::Zoned::now() reads
#   2. No raw RNG entries (rand::thread_rng, rand::rng(), fastrand::,
#      getrandom::, OsRng, uuid::Uuid::new_v4) without cfg gating
#   3. No unbiased tokio::select! (must have `biased;` as first token in block)
#   4. No raw thread spawning (std::thread::spawn, std::thread::Builder::spawn,
#      tokio::task::spawn_blocking) without cfg gating
#   5. No AHashMap / AHashSet in crates/live/src/execution/manager.rs or
#      crates/execution/src/matching_engine/mod.rs
#   6. No direct tokio::net::TcpStream::connect / tokio::net::TcpListener::bind
#      reaches that bypass the nautilus_network::net seam (the seam swaps to
#      turmoil::net under the `turmoil` feature)
#   7. No raw tokio::{time,task,runtime,signal} paths that bypass the madsim
#      facade on production DST paths
#
# A missing ADAPTER_PATHS entry is also a violation: an unmatched glob does not fail
#
# Use '// dst-ok' inline comment to allow specific exceptions.
# Test modules (files under tests/, matching *_tests.rs, or lines inside an
# item gated by `#[cfg(test)]` or `#[cfg(all(..., test, ...))]`) are excluded.
# A cfg(all(...)) gate requires test before any nested predicate.

set -euo pipefail

# Exit cleanly if ripgrep is not installed
if ! command -v rg &> /dev/null; then
  echo "WARNING: ripgrep not found, skipping DST convention checks"
  exit 0
fi

RED='\033[0;31m'
NC='\033[0m'

VIOLATIONS=0
ALLOW_MARKER="dst-ok"

# The 17 in-scope crates per phase3 upstream closure plan.
IN_SCOPE_CRATES=(
  "analysis" "backtest" "common" "core" "cryptography" "data" "execution"
  "indicators" "live" "model" "network" "persistence" "portfolio"
  "risk" "serialization" "system" "trading"
)

# Audited adapter DST-path production files. Static coverage alone does not
# establish runtime eligibility for every capability those files serve.
#
# A file is gated when it carries DST-path runtime logic that could grow a
# banned pattern; the rest stay excluded. Re-audit a file if that changes.
# Files under src/python/ are skipped separately by the /python/ path rule,
# per the repo-wide Python/FFI policy.
#
# CoinAPI excludes module declarations (lib.rs, common/mod.rs, http/mod.rs,
# websocket/mod.rs), common/consts.rs (pure identity constants),
# common/credential.rs (API key resolution from config or environment and
# character validation), factories.rs (construction wiring only),
# common/symbol.rs (pure symbol mapping), http/error.rs (pure error
# classification and retry-delay conversion), http/parse.rs (pure instrument parsing with caller-provided
# timestamps), and websocket/error.rs (pure error variants).
#
# Kalshi gates config, the HTTP client, quota, the data client, book sync,
# execution collection, account, context, reports, settlement, client, stream,
# submit, mutation, and batch, and the WebSocket client and handler.
# Exclusions are module declarations, python/, factories.rs (construction
# wiring), common/consts.rs, common/enums.rs, common/urls.rs, and
# common/parse.rs. common/credential.rs takes a caller-provided timestamp;
# Ed25519 signing is deterministic, but RSA-PSS uses SystemRandom and is not
# seed-stable, so the file stays excluded rather than pretending the RNG is a
# gated seam. http/models.rs, http/query.rs, http/parse.rs, http/error.rs,
# http/history.rs, websocket/messages.rs, websocket/parse.rs,
# websocket/error.rs, data/parse.rs, data/history.rs, and data/lifecycle.rs
# are types or pure mapping. WebSocket simulation stays unclaimed: production
# rejects Tungstenite, and the required Sockudo backend is native-only.
#
# Derive additionally gates signing clocks, credentials derived from those clocks,
# native parsing, rate limits, and instrument collection. Its remaining module
# declarations, constants, enums, errors, URLs, factories, retry classifiers,
# configuration/credential/signing-context resolvers, and WebSocket context
# container carry no async/time/RNG boundary. Python bindings stay excluded.
#
# FinFeed excludes module declarations, identity constants, credential resolution,
# factories.rs (construction wiring), common/symbol.rs (pure symbol mapping),
# http/parse.rs (pure instrument parsing with caller-provided timestamps), and
# pure error classification.
#
# Lighter excludes Python bindings and signing test fixtures.
#
# The following exclusions apply to OKX:
# - Module declarations: lib.rs and the common/http/websocket mod.rs files.
# - Pure venue types: common/enums.rs, websocket/enums.rs, both error.rs
#   files, common/models.rs.
# - Pure tables and mappings: common/urls.rs, common/consts.rs (pure
#   predicates, validators, and resolvers; contains-only retry lookup).
# - Deterministic helpers: common/credential.rs (caller-provided timestamp;
#   config-or-environment resolution), common/failure.rs.
# - Construction wiring only: factories.rs.
# - Test-only or placeholder: common/testing.rs, http/parse.rs.

ADAPTER_PATHS=(
  "crates/adapters/aperiodic/src/config.rs"
  "crates/adapters/aperiodic/src/data.rs"
  "crates/adapters/aperiodic/src/http/client.rs"
  "crates/adapters/aperiodic/src/http/history.rs"
  "crates/adapters/aperiodic/src/http/parse.rs"
  "crates/adapters/aperiodic/src/loaders.rs"
  "crates/adapters/aperiodic/src/parquet.rs"
  "crates/adapters/aperiodic/src/websocket/client.rs"
  "crates/adapters/aperiodic/src/websocket/replay.rs"
  "crates/adapters/coinapi/src/config.rs"
  "crates/adapters/coinapi/src/data.rs"
  "crates/adapters/coinapi/src/loaders.rs"
  "crates/adapters/coinapi/src/http/client.rs"
  "crates/adapters/coinapi/src/http/models.rs"
  "crates/adapters/coinapi/src/http/query.rs"
  "crates/adapters/coinapi/src/websocket/client.rs"
  "crates/adapters/coinapi/src/websocket/messages.rs"
  "crates/adapters/coinapi/src/websocket/parse.rs"

  "crates/adapters/derive/src/book/recovery.rs"
  "crates/adapters/derive/src/book/sync.rs"
  "crates/adapters/derive/src/common/parse.rs"
  "crates/adapters/derive/src/common/rate_limit.rs"
  "crates/adapters/derive/src/config.rs"
  "crates/adapters/derive/src/data.rs"
  "crates/adapters/derive/src/execution.rs"
  "crates/adapters/derive/src/http/client.rs"
  "crates/adapters/derive/src/http/models.rs"
  "crates/adapters/derive/src/http/query.rs"
  "crates/adapters/derive/src/http/parse.rs"
  "crates/adapters/derive/src/signing/encoding.rs"
  "crates/adapters/derive/src/signing/nonce.rs"
  "crates/adapters/derive/src/signing/auth.rs"
  "crates/adapters/derive/src/signing/eip712.rs"
  "crates/adapters/derive/src/signing/modules/trade.rs"
  "crates/adapters/derive/src/providers.rs"
  "crates/adapters/derive/src/websocket/client.rs"
  "crates/adapters/derive/src/websocket/dispatch.rs"
  "crates/adapters/derive/src/websocket/handler.rs"
  "crates/adapters/derive/src/websocket/messages.rs"
  "crates/adapters/derive/src/websocket/parse.rs"

  "crates/adapters/finfeed/src/config.rs"
  "crates/adapters/finfeed/src/data.rs"
  "crates/adapters/finfeed/src/history.rs"
  "crates/adapters/finfeed/src/parse.rs"
  "crates/adapters/finfeed/src/data/poll.rs"
  "crates/adapters/finfeed/src/http/client.rs"
  "crates/adapters/finfeed/src/http/models.rs"
  "crates/adapters/finfeed/src/http/query.rs"
  "crates/adapters/finfeed/src/instruments.rs"
  "crates/adapters/finfeed/src/loaders.rs"
  "crates/adapters/finfeed/src/websocket/client.rs"
  "crates/adapters/finfeed/src/websocket/messages.rs"
  "crates/adapters/finfeed/src/websocket/parse.rs"

  "crates/adapters/gridnews/src/config.rs"
  "crates/adapters/gridnews/src/data.rs"
  "crates/adapters/gridnews/src/http.rs"
  "crates/adapters/gridnews/src/stream.rs"

  "crates/adapters/kalshi/src/book/sync.rs"
  "crates/adapters/kalshi/src/config.rs"
  "crates/adapters/kalshi/src/data.rs"
  "crates/adapters/kalshi/src/execution.rs"
  "crates/adapters/kalshi/src/execution/account.rs"
  "crates/adapters/kalshi/src/execution/batch.rs"
  "crates/adapters/kalshi/src/execution/context.rs"
  "crates/adapters/kalshi/src/execution/mutation.rs"
  "crates/adapters/kalshi/src/execution/reports.rs"
  "crates/adapters/kalshi/src/execution/settlement.rs"
  "crates/adapters/kalshi/src/execution/snapshot.rs"
  "crates/adapters/kalshi/src/execution/stream.rs"
  "crates/adapters/kalshi/src/execution/submit.rs"
  "crates/adapters/kalshi/src/http/client.rs"
  "crates/adapters/kalshi/src/http/quota.rs"
  "crates/adapters/kalshi/src/providers.rs"
  "crates/adapters/kalshi/src/websocket/client.rs"
  "crates/adapters/kalshi/src/websocket/handler.rs"

  "crates/adapters/lighter/src/book/mod.rs"
  "crates/adapters/lighter/src/book/recovery.rs"
  "crates/adapters/lighter/src/book/sync.rs"
  "crates/adapters/lighter/src/collateral.rs"
  "crates/adapters/lighter/src/common/consts.rs"
  "crates/adapters/lighter/src/common/credential.rs"
  "crates/adapters/lighter/src/common/deployment.rs"
  "crates/adapters/lighter/src/common/enums.rs"
  "crates/adapters/lighter/src/common/mod.rs"
  "crates/adapters/lighter/src/common/parse.rs"
  "crates/adapters/lighter/src/common/rate_limit.rs"
  "crates/adapters/lighter/src/common/settlement.rs"
  "crates/adapters/lighter/src/common/symbol.rs"
  "crates/adapters/lighter/src/common/urls.rs"
  "crates/adapters/lighter/src/config.rs"
  "crates/adapters/lighter/src/data/lifecycle.rs"
  "crates/adapters/lighter/src/data/limits.rs"
  "crates/adapters/lighter/src/data/market_stats.rs"
  "crates/adapters/lighter/src/data/mod.rs"
  "crates/adapters/lighter/src/execution/binary_options.rs"
  "crates/adapters/lighter/src/execution/mod.rs"
  "crates/adapters/lighter/src/execution/orders.rs"
  "crates/adapters/lighter/src/execution/probes.rs"
  "crates/adapters/lighter/src/execution/recovery.rs"
  "crates/adapters/lighter/src/execution/reports.rs"
  "crates/adapters/lighter/src/execution/settlement.rs"
  "crates/adapters/lighter/src/execution/startup.rs"
  "crates/adapters/lighter/src/execution/stream.rs"
  "crates/adapters/lighter/src/execution/transactions.rs"
  "crates/adapters/lighter/src/factories.rs"
  "crates/adapters/lighter/src/http/client.rs"
  "crates/adapters/lighter/src/http/error.rs"
  "crates/adapters/lighter/src/http/mod.rs"
  "crates/adapters/lighter/src/http/models.rs"
  "crates/adapters/lighter/src/http/parse.rs"
  "crates/adapters/lighter/src/http/query.rs"
  "crates/adapters/lighter/src/lib.rs"
  "crates/adapters/lighter/src/signing/auth_token.rs"
  "crates/adapters/lighter/src/signing/curve/ecgfp5.rs"
  "crates/adapters/lighter/src/signing/curve/mod.rs"
  "crates/adapters/lighter/src/signing/curve/scalar.rs"
  "crates/adapters/lighter/src/signing/ecdsa.rs"
  "crates/adapters/lighter/src/signing/field/goldilocks.rs"
  "crates/adapters/lighter/src/signing/field/mod.rs"
  "crates/adapters/lighter/src/signing/field/quintic.rs"
  "crates/adapters/lighter/src/signing/hash/mod.rs"
  "crates/adapters/lighter/src/signing/hash/params.rs"
  "crates/adapters/lighter/src/signing/hash/poseidon2.rs"
  "crates/adapters/lighter/src/signing/mod.rs"
  "crates/adapters/lighter/src/signing/nonce.rs"
  "crates/adapters/lighter/src/signing/schnorr/key.rs"
  "crates/adapters/lighter/src/signing/schnorr/mod.rs"
  "crates/adapters/lighter/src/signing/schnorr/sig.rs"
  "crates/adapters/lighter/src/signing/tx/encode.rs"
  "crates/adapters/lighter/src/signing/tx/mod.rs"
  "crates/adapters/lighter/src/signing/tx/types.rs"
  "crates/adapters/lighter/src/websocket/account_state.rs"
  "crates/adapters/lighter/src/websocket/client.rs"
  "crates/adapters/lighter/src/websocket/dispatch.rs"
  "crates/adapters/lighter/src/websocket/error.rs"
  "crates/adapters/lighter/src/websocket/handler.rs"
  "crates/adapters/lighter/src/websocket/messages.rs"
  "crates/adapters/lighter/src/websocket/mod.rs"
  "crates/adapters/lighter/src/websocket/parse.rs"

  "crates/adapters/okx/src/book/mod.rs"
  "crates/adapters/okx/src/book/recovery.rs"
  "crates/adapters/okx/src/book/sync.rs"
  "crates/adapters/okx/src/common/parse.rs"
  "crates/adapters/okx/src/common/task.rs"
  "crates/adapters/okx/src/config.rs"
  "crates/adapters/okx/src/data.rs"
  "crates/adapters/okx/src/execution.rs"
  "crates/adapters/okx/src/http/client.rs"
  "crates/adapters/okx/src/http/models.rs"
  "crates/adapters/okx/src/http/query.rs"
  "crates/adapters/okx/src/websocket/client.rs"
  "crates/adapters/okx/src/websocket/dispatch.rs"
  "crates/adapters/okx/src/websocket/handler.rs"
  "crates/adapters/okx/src/websocket/messages.rs"
  "crates/adapters/okx/src/websocket/parse.rs"
  "crates/adapters/okx/src/websocket/subscription.rs"
)

# Rule-1 L-dispositioned sites from the codebase audit: log timing, progress
# reporting, and audit-only uses that do not affect DST-path state.
# Logging files appear here because timestamp generation for log records is
# explicitly scoped out of the determinism contract.
RULE1_ALLOWLIST=(
  "crates/common/src/cache/mod.rs"
  "crates/common/src/logging/bridge.rs"
  "crates/common/src/logging/writer.rs"
  "crates/model/src/defi/reporting.rs"
)

# Build ripgrep --glob patterns for in-scope crates.
GLOBS=()
for c in "${IN_SCOPE_CRATES[@]}"; do
  GLOBS+=(--glob "crates/$c/src/**/*.rs")
done
for path in "${ADAPTER_PATHS[@]}"; do
  GLOBS+=(--glob "$path")
done

NL='
'

# Per-file import facts resolve in one ripgrep pass each; scanning at the call
# sites instead cost one ripgrep process per candidate line. Sets are plain
# strings rather than associative arrays because macOS ships bash 3, padded
# with newlines on both sides so a membership test anchors to a whole path.
# The padding is applied at the call site because command substitution strips
# trailing newlines.
scan_matching_files() {
  rg -lU "$1" "${GLOBS[@]}" --type rust crates 2> /dev/null || true
}

FILES_IMPORTING_STD_INSTANT="$NL$(scan_matching_files \
  'use\s+std::[^;]*\btime::(Instant\b|\{[^}]*\bInstant\b)')$NL"
FILES_IMPORTING_STD_SYSTEM_TIME="$NL$(scan_matching_files \
  'use\s+std::[^;]*\btime::(SystemTime\b|\{[^}]*\bSystemTime\b)')$NL"
FILES_IMPORTING_JIFF_TIMESTAMP="$NL$(scan_matching_files \
  'use\s+jiff::(Timestamp\b|\{[^}]*\bTimestamp\b)')$NL"
FILES_IMPORTING_JIFF_ZONED="$NL$(scan_matching_files \
  'use\s+jiff::(Zoned\b|\{[^}]*\bZoned\b)')$NL"

# Normalize Windows backslash paths to POSIX so path matching works under
# Git Bash / MSYS2. Callers must pass results through this before matching.
normalize_path() {
  printf '%s' "${1//\\//}"
}

# Skip test infrastructure and non-DST-path bindings within in-scope crates.
# Python bindings and FFI live behind their own feature gates and are not part
# of the simulation path, so DST bans do not apply there.
is_test_path() {
  local file
  file=$(normalize_path "$1")
  [[ "$file" =~ /tests/ ]] && return 0
  [[ "$file" =~ /tests\.rs$ ]] && return 0
  [[ "$file" =~ _test\.rs$ ]] && return 0
  [[ "$file" =~ _tests\.rs$ ]] && return 0
  [[ "$file" =~ /python/ ]] && return 0
  [[ "$file" =~ /ffi/ ]] && return 0
  return 1
}

# Skip rustdoc example lines like `/// let x = std::time::Instant::now();`
is_doc_comment() {
  local content="$1"
  [[ "$content" =~ ^[[:space:]]*/// ]] && return 0
  [[ "$content" =~ ^[[:space:]]*//! ]] && return 0
  return 1
}

# shellcheck source=.pre-commit-hooks/rust_test_scope.bash
source "$(dirname "${BASH_SOURCE[0]}")/rust_test_scope.bash"

is_in_rule1_allowlist() {
  local file
  file=$(normalize_path "$1")
  local entry
  for entry in "${RULE1_ALLOWLIST[@]}"; do
    [[ "$file" == "$entry" ]] && return 0
  done
  return 1
}

# Detect whether a file imports Instant / SystemTime from std::time. Bare
# `Instant::now()` / `SystemTime::now()` calls are only flagged when the
# enclosing file actually pulls the type in from std::time. Covers every
# in-repo shape:
#   - `use std::time::Instant;`
#   - `use std::time::{Duration, Instant};`
#   - `use std::{time::Instant, ...};`                    (sibling brace)
#   - `use std::{thread, time::{Duration, Instant}};`     (nested brace)
#   - `use std::{..., time::SystemTime, ...};`            (sibling brace)
# The multi-line flag (-U) handles use statements that wrap onto multiple
# lines, which several in-scope crates do.
file_imports_std_instant() {
  [[ "$FILES_IMPORTING_STD_INSTANT" == *"$NL$1$NL"* ]]
}

file_imports_std_system_time() {
  [[ "$FILES_IMPORTING_STD_SYSTEM_TIME" == *"$NL$1$NL"* ]]
}

# Detect whether a file imports `Timestamp` from Jiff so bare
# `Timestamp::now()` calls can be flagged. Covers single, brace-list, and aliased
# forms:
#   - `use jiff::Timestamp;`
#   - `use jiff::{..., Timestamp, ...};`
#   - `use jiff::Timestamp as _;`
file_imports_jiff_timestamp() {
  [[ "$FILES_IMPORTING_JIFF_TIMESTAMP" == *"$NL$1$NL"* ]]
}

file_imports_jiff_zoned() {
  [[ "$FILES_IMPORTING_JIFF_ZONED" == *"$NL$1$NL"* ]]
}

# Extract aliases such as `use jiff::{Timestamp as Ts, Zoned as Z};` so renamed
# imports cannot bypass Rule 1.
jiff_clock_aliases() {
  rg -oU 'use\s+jiff::[^;]*;' "$1" 2> /dev/null |
    rg -o '\b(Timestamp|Zoned)[[:space:]]+as[[:space:]]+[A-Za-z_][A-Za-z0-9_]*' 2> /dev/null |
    sed -E 's/.*[[:space:]]as[[:space:]]+//' |
    rg -v '^_$' || true
}

# Return 0 if any of the 15 lines preceding `line_num` in `file` carry a cfg
# attribute that excludes madsim. Test gates are bounded by is_in_test_module.
has_preceding_dst_cfg() {
  local file="$1"
  local line_num="$2"
  local start_line=$((line_num - 15))
  ((start_line < 1)) && start_line=1

  grep -qE '#\[cfg\(not\(all\(feature[[:space:]]*=[[:space:]]*"simulation"[[:space:]]*,[[:space:]]*madsim\)\)\)\]|#\[cfg\(not\(madsim\)\)\]' \
    < <(sed -n "${start_line},$((line_num - 1))p" "$file" 2> /dev/null)
}

report() {
  local rule="$1"
  local file="$2"
  local line="$3"
  local content="$4"
  local hint="$5"

  local trimmed="${content#"${content%%[![:space:]]*}"}"
  echo -e "${RED}Error ($rule):${NC} $file:$line"
  echo "  Found: $trimmed"
  [[ -n "$hint" ]] && echo "  Hint:  $hint"
  echo
  VIOLATIONS=$((VIOLATIONS + 1))
}

################################################################################
# Adapter path coverage: every audited adapter file must exist
################################################################################

# Fail loudly instead of silently skipping a moved file
echo "Checking DST adapter path coverage..."

for adapter_path in "${ADAPTER_PATHS[@]}"; do
  if [[ ! -f "$adapter_path" ]]; then
    report "coverage" "$adapter_path" "0" "(file not found)" \
      "Update ADAPTER_PATHS to the file's new location"
  fi
done

################################################################################
# Rule 1: direct std::time clock reads
################################################################################

echo "Checking direct std::time clock reads..."

check_rule1_hit() {
  local file="$1"
  local line_num="$2"
  local content="$3"

  [[ -z "$file" ]] && return
  local norm_file
  norm_file=$(normalize_path "$file")
  is_test_path "$norm_file" && return
  is_in_test_module "$file" "$line_num" && return
  is_doc_comment "$content" && return
  [[ "$content" =~ $ALLOW_MARKER ]] && return
  is_in_rule1_allowlist "$norm_file" && return

  # Allowlist: the wall-clock seam definition site in core::time.
  if [[ "$norm_file" == "crates/core/src/time.rs" ]] &&
    [[ "$content" =~ SystemTime::now ]]; then
    return
  fi

  report "rule1" "$norm_file" "$line_num" "$content" \
    "Route through nautilus_core::time::duration_since_unix_epoch or a DST seam"
}

# Fully-qualified reads are caught everywhere.
while IFS=: read -r file line_num content; do
  check_rule1_hit "$file" "$line_num" "$content"
done < <(rg -n --no-heading \
  'std::time::Instant::now\(\)|std::time::SystemTime::now\(\)' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

# Bare `Instant::now()` counts only when the file imports std::time::Instant.
while IFS=: read -r file line_num content; do
  [[ -z "$file" ]] && continue
  file_imports_std_instant "$file" || continue
  [[ "$content" =~ (tokio|madsim|dst)::time::Instant ]] && continue
  check_rule1_hit "$file" "$line_num" "$content"
done < <(rg -n --no-heading \
  '\bInstant::now\(\)' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

# Bare `SystemTime::now()` counts only when the file imports std::time::SystemTime.
while IFS=: read -r file line_num content; do
  [[ -z "$file" ]] && continue
  file_imports_std_system_time "$file" || continue
  [[ "$content" =~ madsim::time::SystemTime ]] && continue
  check_rule1_hit "$file" "$line_num" "$content"
done < <(rg -n --no-heading \
  '\bSystemTime::now\(\)' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

# Fully-qualified Jiff wall-clock reads are always caught.
while IFS=: read -r file line_num content; do
  check_rule1_hit "$file" "$line_num" "$content"
done < <(rg -n --no-heading \
  'jiff::(Timestamp|Zoned)::now\(\)' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

# Bare `Timestamp::now()` counts only when the file imports jiff::Timestamp.
while IFS=: read -r file line_num content; do
  [[ -z "$file" ]] && continue
  file_imports_jiff_timestamp "$file" || continue
  check_rule1_hit "$file" "$line_num" "$content"
done < <(rg -n --no-heading \
  '\bTimestamp::now\(\)' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

# Bare `Zoned::now()` counts only when the file imports jiff::Zoned.
while IFS=: read -r file line_num content; do
  [[ -z "$file" ]] && continue
  file_imports_jiff_zoned "$file" || continue
  check_rule1_hit "$file" "$line_num" "$content"
done < <(rg -n --no-heading \
  '\bZoned::now\(\)' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

# Renamed Timestamp/Zoned imports must not bypass the bare-call checks above.
# ripgrep omits the path when it searches one explicit file
while IFS= read -r file; do
  while IFS= read -r alias; do
    [[ -z "$alias" ]] && continue
    while IFS=: read -r line_num content; do
      check_rule1_hit "$file" "$line_num" "$content"
    done < <(rg -n --no-heading "\\b${alias}::now\\(\\)" "$file" 2> /dev/null || true)
  done < <(jiff_clock_aliases "$file")
done < <(rg -lU 'use\s+jiff::[^;]*\b(Timestamp|Zoned)[[:space:]]+as[[:space:]]' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

################################################################################
# Rule 2: raw RNG imports
################################################################################

echo "Checking raw RNG usage..."

while IFS=: read -r file line_num content; do
  [[ -z "$file" ]] && continue
  is_test_path "$file" && continue
  is_in_test_module "$file" "$line_num" && continue
  is_doc_comment "$content" && continue
  [[ "$content" =~ $ALLOW_MARKER ]] && continue

  has_preceding_dst_cfg "$file" "$line_num" && continue

  report "rule2" "$file" "$line_num" "$content" \
    "Route RNG through a seeded source; madsim::rand under cfg(madsim)"
done < <(rg -n --no-heading \
  '(?:^|[^:])rand::thread_rng|(?:^|[^:])rand::rng\(\)|fastrand::|getrandom::|\bOsRng\b|\bUuid::new_v4\(\)' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

################################################################################
# Rule 3: unbiased tokio::select!
################################################################################

echo "Checking tokio::select! biased; discipline..."

while IFS=: read -r file line_num content; do
  [[ -z "$file" ]] && continue
  is_test_path "$file" && continue
  is_in_test_module "$file" "$line_num" && continue
  is_doc_comment "$content" && continue
  [[ "$content" =~ $ALLOW_MARKER ]] && continue

  # Check the three lines after the select! opening for `biased;`.
  next_window=$(sed -n "$((line_num + 1)),$((line_num + 3))p" "$file" 2> /dev/null)
  if [[ "$next_window" == *'biased;'* ]]; then
    continue
  fi

  report "rule3" "$file" "$line_num" "$content" \
    "Add 'biased;' as the first token inside the select! block"
done < <(rg -n --no-heading \
  'tokio::select!\s*\{' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

################################################################################
# Rule 4: raw thread spawning outside cfg(test) and cfg(not(madsim))
################################################################################

echo "Checking raw thread spawning..."

while IFS=: read -r file line_num content; do
  [[ -z "$file" ]] && continue
  is_test_path "$file" && continue
  is_in_test_module "$file" "$line_num" && continue
  is_doc_comment "$content" && continue
  [[ "$content" =~ $ALLOW_MARKER ]] && continue

  has_preceding_dst_cfg "$file" "$line_num" && continue

  report "rule4" "$file" "$line_num" "$content" \
    "Wrap the spawn in #[cfg(not(all(feature = \"simulation\", madsim)))] or add '// dst-ok'"
done < <(rg -n --no-heading \
  'std::thread::spawn\b|std::thread::Builder::new\(\)|tokio::task::spawn_blocking' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

################################################################################
# Rule 5: AHashMap / AHashSet in reconciliation manager and matching engine
################################################################################

RULE5_FILES=(
  "crates/live/src/execution/manager.rs"
  "crates/execution/src/matching_engine/mod.rs"
)

for rule5_file in "${RULE5_FILES[@]}"; do
  echo "Checking AHashMap / AHashSet in $rule5_file..."

  # A missing entry is itself a violation: silently skipping a moved file
  # disarms the determinism guard (this happened when the reconciliation
  # manager moved from crates/live/src/manager.rs).
  if [[ ! -f "$rule5_file" ]]; then
    report "rule5" "$rule5_file" "0" "(file not found)" \
      "Update RULE5_FILES to the file's new location"
    continue
  fi

  # ripgrep omits the path when it searches one explicit file
  while IFS=: read -r line_num content; do
    [[ -z "$line_num" ]] && continue
    is_in_test_module "$rule5_file" "$line_num" && continue
    is_doc_comment "$content" && continue
    [[ "$content" =~ $ALLOW_MARKER ]] && continue

    report "rule5" "$rule5_file" "$line_num" "$content" \
      "Use IndexMap / IndexSet for deterministic iteration order"
  done < <(rg -n --no-heading '\bAHash(Map|Set)\b' "$rule5_file" 2> /dev/null || true)
done

################################################################################
# Rule 6: direct tokio::net::TcpStream / TcpListener reaches that bypass the
#         nautilus_network::net seam
################################################################################

echo "Checking direct tokio::net TCP reaches..."

# The seam itself re-exports tokio::net under cfg(not(turmoil)); allow it.
RULE6_ALLOWLIST=(
  "crates/network/src/net.rs"
)

is_in_rule6_allowlist() {
  local file
  file=$(normalize_path "$1")
  local entry
  for entry in "${RULE6_ALLOWLIST[@]}"; do
    [[ "$file" == "$entry" ]] && return 0
  done
  return 1
}

# Detect whether a file imports the `tokio::net` module (or a member from it)
# above `line_num`, so bare `TcpStream::connect` / `TcpListener::bind` calls
# can be flagged at sites that the import is actually in scope for. Imports
# living below the call site (e.g. inside an inline `#[cfg(test)]` module)
# do not bring the type into scope above them. Covers single, brace-list,
# nested-brace, and aliased forms:
#   - `use tokio::net;`
#   - `use tokio::net as net;`
#   - `use tokio::net::TcpStream;`
#   - `use tokio::net::{TcpStream, TcpListener};`
#   - `use tokio::{net, io};`
#   - `use tokio::{io, net::TcpStream};`
#   - `use tokio::{io::{AsyncRead, AsyncWrite}, net::TcpStream};`
# `[^;]*` (rather than the narrower `\{[^}]*\}` brace match) handles nested
# trees because Rust use statements always terminate at the next `;`.
imports_tokio_net_before_line() {
  local file="$1"
  local line_num="$2"
  sed -n "1,${line_num}p" "$file" 2> /dev/null |
    rg -qU 'use\s+tokio::[^;]*\bnet\b' 2> /dev/null
}

check_rule6_hit() {
  local file="$1"
  local line_num="$2"
  local content="$3"

  [[ -z "$file" ]] && return
  is_test_path "$file" && return
  is_in_test_module "$file" "$line_num" && return
  is_doc_comment "$content" && return
  [[ "$content" =~ $ALLOW_MARKER ]] && return
  is_in_rule6_allowlist "$file" && return

  report "rule6" "$file" "$line_num" "$content" \
    "Route through nautilus_network::net::{TcpStream, TcpListener} so the turmoil cfg-swap covers it"
}

# Fully-qualified reaches are caught everywhere.
while IFS=: read -r file line_num content; do
  check_rule6_hit "$file" "$line_num" "$content"
done < <(rg -n --no-heading \
  'tokio::net::TcpStream::connect\b|tokio::net::TcpListener::bind\b' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

# Bare `TcpStream::connect` / `TcpListener::bind` count only when the file
# pulls in the `tokio::net` module above the call site. The `use` line itself
# is excluded so import statements never self-flag.
while IFS=: read -r file line_num content; do
  [[ -z "$file" ]] && continue
  [[ "$content" =~ ^[[:space:]]*use[[:space:]]+ ]] && continue
  imports_tokio_net_before_line "$file" "$line_num" || continue
  check_rule6_hit "$file" "$line_num" "$content"
done < <(rg -n --no-heading \
  '\bTcpStream::connect\b|\bTcpListener::bind\b' \
  "${GLOBS[@]}" --type rust crates 2> /dev/null || true)

echo "Checking raw Tokio facade bypasses..."

# These crates use the common madsim facade. Selected adapter paths and the
# network WebSocket client use their corresponding facades and join this scan below.
RULE7_CRATES=(
  "common" "core" "data" "execution" "live" "portfolio" "risk" "system" "trading"
)
RULE7_GLOBS=()
for c in "${RULE7_CRATES[@]}"; do
  RULE7_GLOBS+=(--glob "crates/$c/src/**/*.rs")
done
for path in "${ADAPTER_PATHS[@]}" "crates/network/src/websocket/client.rs"; do
  RULE7_GLOBS+=(--glob "$path")
done

# The facade and the process-wide real Tokio runtime define the seam and are
# therefore allowed to name Tokio directly. `testing.rs` is test infrastructure
# compiled as part of the library rather than production DST behavior.
RULE7_ALLOWLIST=(
  "crates/common/src/live/dst.rs"
  "crates/common/src/live/runtime.rs"
  "crates/common/src/testing.rs"
)

is_in_rule7_allowlist() {
  local file
  file=$(normalize_path "$1")
  local entry
  for entry in "${RULE7_ALLOWLIST[@]}"; do
    [[ "$file" == "$entry" ]] && return 0
  done
  return 1
}

# Print the start line and normalized text for Tokio use statements that
# import one of the facade modules, including rustfmt's merged multiline form.
find_raw_tokio_facade_imports() {
  awk '
    function check_statement() {
      normalized = statement
      gsub(/[[:space:]]+/, " ", normalized)
      direct = "tokio::[[:space:]]*(time|task|runtime|signal)(::|[[:space:]]*(;|as[[:space:]]))"
      merged = "tokio::[[:space:]]*\\{([^;]*[^[:alnum:]_])?(time|task|runtime|signal)([^[:alnum:]_]|$)"
      if (normalized ~ direct || normalized ~ merged) {
        print start_line ":" normalized
      }
      in_statement = 0
      statement = ""
    }

    /^[[:space:]]*(pub[[:space:]]+)?use[[:space:]]+tokio::/ {
      in_statement = 1
      start_line = NR
      statement = $0
      if ($0 ~ /;/) {
        check_statement()
      }
      next
    }

    in_statement {
      statement = statement " " $0
      if ($0 ~ /;/) {
        check_statement()
      }
    }
  ' "$1"
}

while IFS=: read -r file line_num content; do
  [[ -z "$file" ]] && continue
  is_test_path "$file" && continue
  is_in_test_module "$file" "$line_num" && continue
  is_doc_comment "$content" && continue
  [[ "$content" =~ $ALLOW_MARKER ]] && continue
  is_in_rule7_allowlist "$file" && continue
  [[ "$content" =~ ^[[:space:]]*(pub[[:space:]]+)?use[[:space:]] ]] && continue

  has_preceding_dst_cfg "$file" "$line_num" && continue

  report "rule7" "$file" "$line_num" "$content" \
    "Route time, task, runtime, and signal calls through nautilus_common::live::dst or cfg-gate the site"
done < <(rg -n --no-heading \
  'tokio::(time|task|runtime|signal)::|\btokio::spawn\s*\(' \
  "${RULE7_GLOBS[@]}" --type rust crates 2> /dev/null || true)

while IFS= read -r file; do
  while IFS=: read -r line_num content; do
    [[ -z "$line_num" ]] && continue
    is_test_path "$file" && continue
    is_in_test_module "$file" "$line_num" && continue
    [[ "$content" =~ $ALLOW_MARKER ]] && continue
    is_in_rule7_allowlist "$file" && continue

    has_preceding_dst_cfg "$file" "$line_num" && continue

    report "rule7" "$file" "$line_num" "$content" \
      "Import time, task, runtime, and signal through nautilus_common::live::dst or cfg-gate the site"
  done < <(find_raw_tokio_facade_imports "$file")
done < <(rg --files "${RULE7_GLOBS[@]}" --type rust crates)

################################################################################
# Summary
################################################################################

if [ $VIOLATIONS -gt 0 ]; then
  echo -e "${RED}Found $VIOLATIONS DST convention violation(s)${NC}"
  echo
  echo "Add '// dst-ok' inline comment to allow specific exceptions"
  exit 1
fi

echo "✓ All DST conventions are valid"
exit 0
