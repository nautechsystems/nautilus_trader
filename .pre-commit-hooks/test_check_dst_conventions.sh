#!/usr/bin/env bash

set -euo pipefail

if ! command -v rg &> /dev/null; then
  echo "ERROR: ripgrep is required for DST convention hook tests" >&2
  echo "       install from: https://github.com/BurntSushi/ripgrep#installation" >&2
  exit 1
fi

REPO_ROOT=$(git rev-parse --show-toplevel)
HOOK="$REPO_ROOT/.pre-commit-hooks/check_dst_conventions.sh"

CASE_ROOT=$(mktemp -d)
trap 'rm -rf "$CASE_ROOT"' EXIT

create_case() {
  local case_dir="$1"
  local crate

  for crate in \
    analysis backtest common core cryptography data execution indicators live \
    model network persistence portfolio risk serialization system trading; do
    mkdir -p "$case_dir/crates/$crate/src"
  done

  mkdir -p \
    "$case_dir/crates/live/src/execution" \
    "$case_dir/crates/execution/src/matching_engine" \
    "$case_dir/crates/adapters/aperiodic/src/http" \
    "$case_dir/crates/adapters/aperiodic/src/websocket" \
    "$case_dir/crates/adapters/coinapi/src/http" \
    "$case_dir/crates/adapters/coinapi/src/websocket" \
    "$case_dir/crates/adapters/finfeed/src/data" \
    "$case_dir/crates/adapters/finfeed/src/http" \
    "$case_dir/crates/adapters/finfeed/src/websocket" \
    "$case_dir/crates/adapters/gridnews/src" \
    "$case_dir/crates/adapters/okx/src/book" \
    "$case_dir/crates/adapters/okx/src/common" \
    "$case_dir/crates/adapters/okx/src/http" \
    "$case_dir/crates/adapters/okx/src/websocket"
  : > "$case_dir/crates/live/src/execution/manager.rs"
  : > "$case_dir/crates/execution/src/matching_engine/mod.rs"
  for adapter_path in \
    config.rs data.rs http/client.rs http/history.rs http/parse.rs loaders.rs parquet.rs \
    websocket/client.rs websocket/replay.rs; do
    : > "$case_dir/crates/adapters/aperiodic/src/$adapter_path"
  done
  for adapter_path in \
    config.rs data.rs loaders.rs \
    http/client.rs http/models.rs http/query.rs \
    websocket/client.rs websocket/messages.rs websocket/parse.rs; do
    : > "$case_dir/crates/adapters/coinapi/src/$adapter_path"
  done
  for adapter_path in \
    config.rs data.rs history.rs parse.rs data/poll.rs loaders.rs \
    http/client.rs http/models.rs http/query.rs instruments.rs \
    websocket/client.rs websocket/messages.rs websocket/parse.rs; do
    : > "$case_dir/crates/adapters/finfeed/src/$adapter_path"
  done
  for adapter_path in config.rs data.rs http.rs stream.rs; do
    : > "$case_dir/crates/adapters/gridnews/src/$adapter_path"
  done
  for adapter_path in \
    book/sync.rs config.rs data.rs execution.rs \
    execution/account.rs execution/batch.rs execution/context.rs \
    execution/mutation.rs execution/reports.rs execution/settlement.rs \
    execution/snapshot.rs execution/stream.rs execution/submit.rs \
    http/client.rs http/quota.rs providers.rs \
    websocket/client.rs websocket/handler.rs; do
    mkdir -p "$(dirname "$case_dir/crates/adapters/kalshi/src/$adapter_path")"
    : > "$case_dir/crates/adapters/kalshi/src/$adapter_path"
  done
  for adapter_path in \
    book/mod.rs book/recovery.rs book/sync.rs collateral.rs common/consts.rs \
    common/credential.rs common/deployment.rs common/enums.rs common/mod.rs common/parse.rs \
    common/rate_limit.rs common/settlement.rs common/symbol.rs common/urls.rs config.rs \
    data/lifecycle.rs data/limits.rs data/market_stats.rs data/mod.rs \
    execution/binary_options.rs execution/mod.rs execution/orders.rs execution/probes.rs \
    execution/recovery.rs execution/reports.rs execution/settlement.rs execution/startup.rs \
    execution/stream.rs execution/transactions.rs factories.rs http/client.rs http/error.rs \
    http/mod.rs http/models.rs http/parse.rs http/query.rs lib.rs signing/auth_token.rs \
    signing/curve/ecgfp5.rs signing/curve/mod.rs signing/curve/scalar.rs signing/ecdsa.rs \
    signing/field/goldilocks.rs signing/field/mod.rs signing/field/quintic.rs \
    signing/hash/mod.rs signing/hash/params.rs signing/hash/poseidon2.rs signing/mod.rs \
    signing/nonce.rs signing/schnorr/key.rs signing/schnorr/mod.rs signing/schnorr/sig.rs \
    signing/tx/encode.rs signing/tx/mod.rs \
    signing/tx/types.rs websocket/account_state.rs websocket/client.rs websocket/dispatch.rs \
    websocket/error.rs websocket/handler.rs websocket/messages.rs websocket/mod.rs \
    websocket/parse.rs; do
    mkdir -p "$(dirname "$case_dir/crates/adapters/lighter/src/$adapter_path")"
    : > "$case_dir/crates/adapters/lighter/src/$adapter_path"
  done
  for adapter_path in \
    book/mod.rs book/recovery.rs book/sync.rs \
    common/parse.rs common/task.rs \
    config.rs data.rs execution.rs \
    http/client.rs http/models.rs http/query.rs \
    websocket/client.rs websocket/dispatch.rs websocket/handler.rs \
    websocket/messages.rs websocket/parse.rs websocket/subscription.rs; do
    : > "$case_dir/crates/adapters/okx/src/$adapter_path"
  done

  for adapter_path in \
    book/recovery.rs book/sync.rs \
    common/parse.rs common/rate_limit.rs \
    config.rs data.rs execution.rs \
    http/client.rs http/models.rs http/query.rs http/parse.rs \
    signing/encoding.rs signing/nonce.rs signing/auth.rs signing/eip712.rs \
    signing/modules/trade.rs providers.rs \
    websocket/client.rs websocket/dispatch.rs websocket/handler.rs \
    websocket/messages.rs websocket/parse.rs; do
    mkdir -p "$(dirname "$case_dir/crates/adapters/derive/src/$adapter_path")"
    : > "$case_dir/crates/adapters/derive/src/$adapter_path"
  done
}

run_hook() {
  local case_dir="$1"

  set +e
  (cd "$case_dir" && bash "$HOOK") > "$case_dir/output.txt" 2>&1
  RUN_STATUS=$?
  set -e
}

# Reports carry ANSI color between the rule and the path, so compare plain text
strip_color() {
  local esc
  esc=$(printf '\033')
  sed "s/${esc}\[[0-9;]*m//g" "$1"
}

valid_case="$CASE_ROOT/valid"
create_case "$valid_case"
printf '%s\n' 'pub fn deterministic() {}' > "$valid_case/crates/common/src/lib.rs"
run_hook "$valid_case"
if [ "$RUN_STATUS" -ne 0 ]; then
  echo "Expected DST convention hook to pass valid input"
  cat "$valid_case/output.txt"
  exit 1
fi
rg -Fq "All DST conventions are valid" "$valid_case/output.txt"

biased_case="$CASE_ROOT/biased"
create_case "$biased_case"
{
  printf '%s\n' \
    'pub async fn deterministic() {' \
    '    tokio::select! {' \
    '        biased;'
  # Exceed the pipe buffer so an early grep match can interrupt the writer.
  printf '        // %131072s\n' ''
  printf '%s\n' \
    '        _ = ready() => {}' \
    '    }' \
    '}'
} > "$biased_case/crates/common/src/lib.rs"
run_hook "$biased_case"
if [ "$RUN_STATUS" -ne 0 ]; then
  echo "Expected DST convention hook to accept biased select with a long following line"
  cat "$biased_case/output.txt"
  exit 1
fi
rg -Fq "All DST conventions are valid" "$biased_case/output.txt"

invalid_case="$CASE_ROOT/invalid"
create_case "$invalid_case"
printf '%s\n' \
  'pub async fn nondeterministic() {' \
  '    let _now = std::time::Instant::now();' \
  '    let _rng = rand::rng();' \
  '    tokio::select! {' \
  '        _ = ready() => {}' \
  '    }' \
  '    std::thread::spawn(run);' \
  '    let _stream = tokio::net::TcpStream::connect("localhost:1").await;' \
  '    tokio::time::sleep(delay).await;' \
  '}' > "$invalid_case/crates/common/src/lib.rs"
printf '%s\n' \
  'use ahash::AHashMap;' \
  'pub type Orders = AHashMap<u64, u64>;' > "$invalid_case/crates/live/src/execution/manager.rs"
run_hook "$invalid_case"
if [ "$RUN_STATUS" -ne 1 ]; then
  echo "Expected DST convention hook to reject violations"
  cat "$invalid_case/output.txt"
  exit 1
fi

for rule in 1 2 3 4 5 6 7; do
  if ! rg -Fq "Error (rule$rule):" "$invalid_case/output.txt"; then
    echo "Expected a rule$rule violation"
    cat "$invalid_case/output.txt"
    exit 1
  fi
done

# Rule 5 searches one explicit file, where ripgrep omits the path, so assert
# the reported location rather than detection alone.
strip_color "$invalid_case/output.txt" > "$invalid_case/plain.txt"
for expected in \
  "Error (rule5): crates/live/src/execution/manager.rs:1" \
  "Error (rule5): crates/live/src/execution/manager.rs:2"; do
  if ! rg -Fq "$expected" "$invalid_case/plain.txt"; then
    echo "Expected a violation reported as: $expected"
    cat "$invalid_case/output.txt"
    exit 1
  fi
done

# Bare clock reads are resolved from per-file import facts and the inline
# `#[cfg(test)]` boundary rather than from the matched line, so cover both
# sides of each decision and two hits in one file.
bare_case="$CASE_ROOT/bare"
create_case "$bare_case"
printf '%s\n' \
  'use std::time::Instant;' \
  'pub fn before_tests() { let _ = Instant::now(); }' \
  '#[cfg(test)]' \
  'mod tests {' \
  '    pub fn after_tests() { let _ = Instant::now(); }' \
  '}' > "$bare_case/crates/core/src/lib.rs"
printf '%s\n' \
  'use std::time::SystemTime;' \
  'pub fn first() { let _ = SystemTime::now(); }' \
  'pub fn second() { let _ = SystemTime::now(); }' > "$bare_case/crates/model/src/lib.rs"
printf '%s\n' \
  'use tokio::time::Instant;' \
  'pub fn tokio_clock() { let _ = Instant::now(); }' > "$bare_case/crates/data/src/lib.rs"
run_hook "$bare_case"
if [ "$RUN_STATUS" -ne 1 ]; then
  echo "Expected DST convention hook to reject bare clock reads"
  cat "$bare_case/output.txt"
  exit 1
fi

strip_color "$bare_case/output.txt" > "$bare_case/plain.txt"

for expected in \
  "Error (rule1): crates/core/src/lib.rs:2" \
  "Error (rule1): crates/model/src/lib.rs:2" \
  "Error (rule1): crates/model/src/lib.rs:3"; do
  if ! rg -Fq "$expected" "$bare_case/plain.txt"; then
    echo "Expected a violation reported as: $expected"
    cat "$bare_case/output.txt"
    exit 1
  fi
done

for unexpected in \
  "Error (rule1): crates/core/src/lib.rs:5" \
  "Error (rule1): crates/data/src/lib.rs"; do
  if rg -Fq "$unexpected" "$bare_case/plain.txt"; then
    echo "Did not expect a violation reported as: $unexpected"
    cat "$bare_case/output.txt"
    exit 1
  fi
done

# Renamed clock imports reach rule 1 through a ripgrep file filter that has to
# stay a superset of the alias extraction it feeds. No file in the tree carries
# such an import, so this case is the only thing holding the two regexes together.
alias_case="$CASE_ROOT/jiff-alias"
create_case "$alias_case"
printf '%s\n' \
  'use jiff::{Timestamp as Ts};' \
  'pub fn renamed() { let _ = Ts::now(); }' > "$alias_case/crates/core/src/lib.rs"
run_hook "$alias_case"
if [ "$RUN_STATUS" -ne 1 ]; then
  echo "Expected DST convention hook to reject a renamed jiff clock read"
  cat "$alias_case/output.txt"
  exit 1
fi

# The alias scan also searches one explicit file, so assert the reported
# location and content rather than detection alone.
strip_color "$alias_case/output.txt" > "$alias_case/plain.txt"
for expected in \
  "Error (rule1): crates/core/src/lib.rs:2" \
  "Found: pub fn renamed() { let _ = Ts::now(); }" \
  "Found 1 DST convention violation(s)"; do
  if ! rg -Fq "$expected" "$alias_case/plain.txt"; then
    echo "Expected the renamed jiff clock read reported as: $expected"
    cat "$alias_case/output.txt"
    exit 1
  fi
done

adapter_case="$CASE_ROOT/adapter"
create_case "$adapter_case"
printf '%s\n' 'pub async fn run() { tokio::time::sleep(delay).await; }' \
  'use tokio::time;' \
  'pub async fn imported() { time::sleep(delay).await; }' \
  > "$adapter_case/crates/adapters/okx/src/data.rs"
printf '%s\n' 'pub async fn run() { tokio::time::sleep(delay).await; }' \
  > "$adapter_case/crates/adapters/okx/src/execution.rs"
printf '%s\n' 'pub async fn run() { tokio::time::sleep(delay).await; }' \
  > "$adapter_case/crates/adapters/okx/src/websocket/dispatch.rs"
printf '%s\n' 'pub async fn run() { tokio::time::sleep(delay).await; }' \
  > "$adapter_case/crates/adapters/okx/src/common/task.rs"
printf '%s\n' 'pub async fn run() { tokio::time::sleep(delay).await; }' \
  > "$adapter_case/crates/adapters/okx/src/config.rs"
printf '%s\n' 'pub async fn run() { tokio::time::sleep(delay).await; }' \
  > "$adapter_case/crates/adapters/okx/src/http/query.rs"
printf '%s\n' 'pub async fn run() { tokio::time::sleep(delay).await; }' \
  > "$adapter_case/crates/adapters/okx/src/websocket/subscription.rs"
printf '%s\n' 'pub async fn run() { tokio::time::sleep(delay).await; }' \
  > "$adapter_case/crates/adapters/derive/src/data.rs"
printf '%s\n' 'pub async fn run() { tokio::time::sleep(delay).await; }' \
  > "$adapter_case/crates/adapters/finfeed/src/instruments.rs"
printf '%s\n' 'pub async fn run() { tokio::time::sleep(delay).await; }' \
  > "$adapter_case/crates/adapters/kalshi/src/data.rs"
run_hook "$adapter_case"
if [ "$RUN_STATUS" -ne 1 ]; then
  echo "Expected the audited OKX path to reject a raw Tokio timer"
  cat "$adapter_case/output.txt"
  exit 1
fi
strip_color "$adapter_case/output.txt" > "$adapter_case/plain.txt"
rg -Fq "Error (rule7): crates/adapters/okx/src/data.rs:1" "$adapter_case/plain.txt"
rg -Fq "Error (rule7): crates/adapters/okx/src/data.rs:2" "$adapter_case/plain.txt"
rg -Fq "Error (rule7): crates/adapters/okx/src/execution.rs:1" "$adapter_case/plain.txt"
rg -Fq "Error (rule7): crates/adapters/okx/src/websocket/dispatch.rs:1" "$adapter_case/plain.txt"
rg -Fq "Error (rule7): crates/adapters/okx/src/common/task.rs:1" "$adapter_case/plain.txt"
rg -Fq "Error (rule7): crates/adapters/okx/src/config.rs:1" "$adapter_case/plain.txt"
rg -Fq "Error (rule7): crates/adapters/okx/src/http/query.rs:1" "$adapter_case/plain.txt"
rg -Fq "Error (rule7): crates/adapters/okx/src/websocket/subscription.rs:1" "$adapter_case/plain.txt"
rg -Fq "Error (rule7): crates/adapters/derive/src/data.rs:1" "$adapter_case/plain.txt"
rg -Fq "Error (rule7): crates/adapters/finfeed/src/instruments.rs:1" "$adapter_case/plain.txt"
rg -Fq "Error (rule7): crates/adapters/kalshi/src/data.rs:1" "$adapter_case/plain.txt"

# A missing audited file must fail loudly; split book files must stay gated
missing_case="$CASE_ROOT/missing-adapter"
create_case "$missing_case"
rm "$missing_case/crates/adapters/okx/src/book/sync.rs"
printf '%s\n' 'pub fn nondeterministic() { let _now = std::time::Instant::now(); }' \
  > "$missing_case/crates/adapters/okx/src/book/recovery.rs"
run_hook "$missing_case"
if [ "$RUN_STATUS" -ne 1 ]; then
  echo "Expected DST convention hook to reject a missing audited file"
  cat "$missing_case/output.txt"
  exit 1
fi
strip_color "$missing_case/output.txt" > "$missing_case/plain.txt"
rg -Fq "Error (coverage): crates/adapters/okx/src/book/sync.rs:0" "$missing_case/plain.txt"
rg -Fq "Error (rule1): crates/adapters/okx/src/book/recovery.rs:1" "$missing_case/plain.txt"

missing_derive_case="$CASE_ROOT/missing-derive"
create_case "$missing_derive_case"
rm "$missing_derive_case/crates/adapters/derive/src/signing/modules/trade.rs"
run_hook "$missing_derive_case"
if [ "$RUN_STATUS" -ne 1 ]; then
  echo "Expected DST convention hook to reject a missing audited Derive file"
  cat "$missing_derive_case/output.txt"
  exit 1
fi
strip_color "$missing_derive_case/output.txt" > "$missing_derive_case/plain.txt"
rg -Fq "Error (coverage): crates/adapters/derive/src/signing/modules/trade.rs:0" "$missing_derive_case/plain.txt"
rg -Fq "Found 1 DST convention violation(s)" "$missing_derive_case/plain.txt"

for shape in \
  use commented_use fn commented_fn module commented_module indented_module \
  hash_use all_first all_last multiline_use native_all native_not; do
  gated_case="$CASE_ROOT/gated-$shape"
  create_case "$gated_case"
  gated_file="$gated_case/crates/live/src/execution/manager.rs"
  case "$shape" in
    use | commented_use)
      printf '%s\n' '#[cfg(test)]' 'use tokio::time;' > "$gated_file"
      if [ "$shape" = commented_use ]; then
        printf '%s\n' '#[cfg(test)]' 'use tokio::time; // Test-only import' > "$gated_file"
      fi
      ;;
    fn | commented_fn)
      printf '%s\n' \
        '#[cfg(test)]' \
        'fn test_clock(' \
        ') {' \
        '    let _ = std::time::Instant::now();' \
        '    tokio::time::sleep(delay);' \
        '}' > "$gated_file"
      if [ "$shape" = commented_fn ]; then
        sed -e 's/{$/{ \/\/ Test-only body/' -e 's/^}/} \/\/ End of test function/' "$gated_file" > "$gated_case/commented.rs"
        cat "$gated_case/commented.rs" > "$gated_file"
      fi
      ;;
    module | commented_module | indented_module | all_first | all_last)
      case "$shape" in
        all_first) gate='#[cfg(all(test, feature = "python"))]' ;;
        all_last) gate='#[cfg(all(feature = "python", test))]' ;;
        *) gate='#[cfg(test)]' ;;
      esac
      printf '%s\n' \
        "$gate" \
        '#[expect(' \
        '    clippy::unused_async,' \
        '    reason = "Exercises attribute continuation"' \
        ')]' \
        'mod tests {' \
        '    fn test_clock() {' \
        '        let _ = std::time::Instant::now();' \
        '        tokio::time::sleep(delay);' \
        '        let _ = AHashMap::<u64, u64>::new();' \
        '    }' \
        '}' > "$gated_file"
      if [ "$shape" = commented_module ]; then
        sed -e 's/{$/{ \/\/ Test-only module/' -e 's/^}/} \/\/ End of test module/' "$gated_file" > "$gated_case/commented.rs"
        cat "$gated_case/commented.rs" > "$gated_file"
      fi
      if [ "$shape" = indented_module ]; then
        sed 's/^/    /' "$gated_file" > "$gated_case/indented.rs"
        {
          printf '%s\n' 'mod outer {'
          cat "$gated_case/indented.rs"
          printf '%s\n' '}'
        } > "$gated_file"
      fi
      ;;
    hash_use)
      printf '%s\n' '#[cfg(test)]' 'use ahash::AHashMap;' > "$gated_file"
      ;;
    native_all | native_not)
      case "$shape" in
        native_all) gate='#[cfg(not(all(feature = "simulation", madsim)))]' ;;
        native_not) gate='#[cfg(not(madsim))]' ;;
      esac
      printf '%s\n' \
        '#[cfg(test)]' \
        'use tokio::time;' \
        "$gate" \
        'fn native() {' \
        '    let _ = rand::rng();' \
        '    std::thread::spawn(run);' \
        '    tokio::time::sleep(delay);' \
        '}' > "$gated_file"
      printf '\n%.0s' 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 >> "$gated_file"
      ;;
    multiline_use)
      printf '%s\n' \
        '#[cfg(test)]' \
        'use tokio::{' \
        '    time,' \
        '};' > "$gated_file"
      ;;
  esac
  production_start=$(awk 'END { print NR }' "$gated_file")
  printf '%s\n' \
    'use tokio::time;' \
    'pub async fn production() {' \
    '    let _ = std::time::Instant::now();' \
    '    let _ = rand::rng();' \
    '    tokio::select! {' \
    '        _ = ready() => {}' \
    '    }' \
    '    std::thread::spawn(run);' \
    '    let _ = AHashMap::<u64, u64>::new();' \
    '    let _ = tokio::net::TcpStream::connect("localhost:1").await;' \
    '    tokio::time::sleep(delay).await;' \
    '}' >> "$gated_file"
  run_hook "$gated_case"
  if [ "$RUN_STATUS" -ne 1 ]; then
    echo "Expected production violations after a test-gated $shape"
    cat "$gated_case/output.txt"
    exit 1
  fi
  strip_color "$gated_case/output.txt" > "$gated_case/plain.txt"
  for rule_offset in 1:3 2:4 3:5 4:8 5:9 6:10 7:11 7:1; do
    rule=${rule_offset%:*}
    line=$((production_start + ${rule_offset#*:}))
    expected="Error (rule$rule): crates/live/src/execution/manager.rs:$line"
    if ! rg -Fxq "$expected" "$gated_case/plain.txt"; then
      echo "Expected a violation after test-gated $shape: $expected"
      cat "$gated_case/output.txt"
      exit 1
    fi
  done
  if ! rg -Fxq 'Found 8 DST convention violation(s)' "$gated_case/plain.txt"; then
    echo "Expected only the eight production violations after test-gated $shape"
    cat "$gated_case/output.txt"
    exit 1
  fi
done

for gate in \
  '#[cfg(all(unix, any(feature = "python", test)))]' \
  '#[cfg(all(any(feature = "python", test), unix))]'; do
  optional_case="$CASE_ROOT/optional-test"
  create_case "$optional_case"
  printf '%s\n' "$gate" 'use tokio::time;' > "$optional_case/crates/common/src/lib.rs"
  run_hook "$optional_case"
  if [ "$RUN_STATUS" -ne 1 ]; then
    echo "Expected production import with optional test gate to be checked: $gate"
    cat "$optional_case/output.txt"
    exit 1
  fi
  strip_color "$optional_case/output.txt" > "$optional_case/plain.txt"
  rg -Fxq 'Error (rule7): crates/common/src/lib.rs:2' "$optional_case/plain.txt"
  rg -Fxq 'Found 1 DST convention violation(s)' "$optional_case/plain.txt"
done

echo "DST convention hook tests passed"
