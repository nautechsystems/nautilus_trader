#!/usr/bin/env bash
# Flag registry crate versions introduced by a Cargo.lock diff less than N days after publication.
#
# Cargo has no built-in equivalent of uv's `exclude-newer`, so this script
# enforces the Rust release cooldown. Runs as a pre-commit hook and on demand:
#
#     scripts/check-cargo-cooldown.sh
#     scripts/check-cargo-cooldown.sh --all --cache /path/to/cooldown-cache
#     scripts/check-cargo-cooldown.sh --days 7
#     scripts/check-cargo-cooldown.sh --base origin/main
#     scripts/check-cargo-cooldown.sh --fix
#     scripts/check-cargo-cooldown.sh --update-db
#
# Publication dates come from a committed JSON database of registry versions,
# discovered at .supply-chain/crate-dates.json or supply-chain/crate-dates.json
# and overridable with --db. Publication dates are immutable, so recorded
# entries are trusted without network access. Entries added to a database that
# already exists at the comparison base are re-verified, including a
# database-only addition, and fail closed when the dates disagree. A database
# absent from the base is a seed: only versions the lockfile diff also
# introduces are re-verified. Versions missing from the database are looked up
# online and reported; record them with --update-db, which mirrors
# every tracked lockfile's registry versions (or the selected --lock subset),
# prunes entries no lock resolves in the full-scope case, and writes atomically.
# update-cargo-dependencies.bash records dates inside its update transaction.
# --timeout sets the limit for each registry request in seconds, an integer in
# [1, 300] that defaults to 15.
#
# --all checks every resolved registry version. With --base, or the
# trusted-base revision in [workspace.metadata.cooldown], it also re-verifies
# database entries absent at that revision under the same seed rule, so a branch
# cannot vouch for dates it adds. A shallow checkout that lacks the configured
# trusted base trusts recorded dates instead; an explicit --base must resolve.
# --cache stores a successful full check for identical locks, policy, audits,
# database, script, and trusted-base content. Diff and repair modes do not use
# this cache.
#
# CI uses CHANGED_BASE_SHA when it resolves. New-branch sentinels and unreachable
# force-push bases fall back to the live origin default branch. An unresolved CI
# base fails closed.
#
# Repeat --lock to gate selected lockfiles. By default, every tracked Cargo.lock
# is checked. A crate version appearing in several locks is checked once.
#
# Policy lives in Cargo.toml [workspace.metadata.cooldown]. A crate listed under
# [workspace.metadata.cooldown.allow] passes despite being fresh, but only when
# a discovered cargo-vet audits.toml carries an audit covering that exact
# version, as either `version = "X"` or `delta = "W -> X"`. Audits are
# discovered at .supply-chain/audits.toml or supply-chain/audits.toml and
# overridable with --audits.
#
# Crates.io packages are checked. Newly introduced versions from other registry
# sources fail closed because this script cannot verify their publication time.
# Workspace members and git dependencies are not cooldown events.
#
# By default this is a read-only gate. `--fix` asks Cargo to restore the prior
# version of each fresh, unallowed upgrade when the diff identifies exactly one
# prior version. The update wrapper snapshots the lockfiles before using this
# mode so any failed or ambiguous repair can restore the whole transaction. It
# passes the snapshot root with --snapshot-dir, which also compares each lock
# with its snapshot so an update the base comparison hides is still repaired.
#
# Exits 0 when every bumped crate is old enough, or allowed with a matching
# audit. Unverifiable versions fail closed; use `SKIP=cargo-cooldown` to commit
# without the gate.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
SCRIPT_PATH="${SCRIPT_DIR}/check-cargo-cooldown.sh"
cd "$REPO_ROOT"

# GIT_DIFF_OPTS overrides --unified and can remove the context lines that name
# each changed package.
unset GIT_DIFF_OPTS

DAYS=""
DAYS_EXPLICIT=false
BASE=HEAD
BASE_EXPLICIT=false
ALL=false
CACHE=""
DB=""
DB_EXPLICIT=false
UPDATE_DB=false
LOCKS=()
LOCKS_EXPLICIT=false
TIMEOUT=15
CARGO_TOML=Cargo.toml
AUDITS=""
AUDITS_EXPLICIT=false
FIX=false
SNAPSHOT_DIR=""

usage() {
  printf 'Usage: scripts/check-cargo-cooldown.sh [--all] [--cache PATH] [--days N] [--base REVISION]\n'
  printf '         [--lock PATH]... [--db PATH] [--update-db] [--timeout SECONDS] [--audits PATH]\n'
  printf '         [--fix] [--snapshot-dir PATH]\n'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --all)
      ALL=true
      shift
      ;;
    --cache)
      (($# >= 2)) && [[ -n "$2" ]] || {
        echo "--cache requires a path" >&2
        usage >&2
        exit 2
      }
      CACHE=$2
      shift 2
      ;;
    --days)
      (($# >= 2)) || {
        echo "--days requires a value" >&2
        usage >&2
        exit 2
      }
      DAYS="$2"
      DAYS_EXPLICIT=true
      shift 2
      ;;
    --base)
      (($# >= 2)) && [[ -n "$2" ]] || {
        echo "--base requires a value" >&2
        usage >&2
        exit 2
      }
      BASE="$2"
      BASE_EXPLICIT=true
      shift 2
      ;;
    --lock)
      (($# >= 2)) || {
        echo "--lock requires a value" >&2
        usage >&2
        exit 2
      }
      LOCKS+=("$2")
      LOCKS_EXPLICIT=true
      shift 2
      ;;
    --db)
      (($# >= 2)) && [[ -n "$2" ]] || {
        echo "--db requires a path" >&2
        usage >&2
        exit 2
      }
      DB=$2
      DB_EXPLICIT=true
      shift 2
      ;;
    --update-db)
      UPDATE_DB=true
      shift
      ;;
    --timeout)
      (($# >= 2)) || {
        echo "--timeout requires a value" >&2
        usage >&2
        exit 2
      }
      TIMEOUT="$2"
      shift 2
      ;;
    --audits)
      (($# >= 2)) || {
        echo "--audits requires a value" >&2
        usage >&2
        exit 2
      }
      AUDITS="$2"
      AUDITS_EXPLICIT=true
      shift 2
      ;;
    --fix)
      FIX=true
      shift
      ;;
    --snapshot-dir)
      (($# >= 2)) || {
        echo "--snapshot-dir requires a value" >&2
        usage >&2
        exit 2
      }
      SNAPSHOT_DIR="$2"
      shift 2
      ;;
    -h | --help)
      sed -n '2,/^$/p' "$SCRIPT_PATH" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ "$ALL" == true && "$FIX" == true ]]; then
  echo "--all cannot be combined with --fix" >&2
  exit 2
fi
if [[ -n "$CACHE" && "$ALL" == false ]]; then
  echo "--cache requires --all" >&2
  exit 2
fi
if [[ "$UPDATE_DB" == true && ("$ALL" == true || "$BASE_EXPLICIT" == true || "$FIX" == true) ]]; then
  echo "--update-db cannot be combined with --all, --base, or --fix" >&2
  exit 2
fi
if [[ "$UPDATE_DB" == true ]]; then
  ALL=true
fi

for tool in git curl jq awk date; do
  command -v "$tool" > /dev/null || {
    echo "Required tool not on PATH: $tool" >&2
    exit 2
  }
done

# Probe a known timestamp because BSD date uses `-d` for another option and can
# accept it without parsing the supplied timestamp.
if [[ $(date -u -d "1970-01-01T00:00:01Z" +%s 2> /dev/null) == "1" ]]; then
  DATE_KIND=gnu
elif [[ $(date -j -u -f '%Y-%m-%dT%H:%M:%S' '1970-01-01T00:00:01' +%s 2> /dev/null) == "1" ]]; then
  DATE_KIND=bsd
else
  echo "Neither GNU nor BSD date can parse an ISO-8601 timestamp" >&2
  exit 2
fi

resolve_origin_default_base() {
  local branch current_head remote_ref resolved

  branch=$(GIT_TERMINAL_PROMPT=0 git ls-remote --symref origin HEAD 2> /dev/null |
    awk '$1 == "ref:" { sub("refs/heads/", "", $2); print $2; exit }')
  if [[ -z "$branch" ]]; then
    return 1
  fi

  remote_ref="refs/remotes/origin/${branch}"
  if ! git rev-parse --verify --quiet "$remote_ref^{commit}" > /dev/null; then
    echo "Origin defaults to ${branch}, but ${remote_ref} is not available locally." >&2
    return 1
  fi

  resolved=$(git merge-base "$remote_ref" HEAD 2> /dev/null || true)
  current_head=$(git rev-parse HEAD)
  if [[ -z "$resolved" || "$resolved" == "$current_head" ]]; then
    return 1
  fi
  printf '%s\n' "$resolved"
}

if [[ "$ALL" == false && "$BASE_EXPLICIT" == false && (-n "${CHANGED_BASE_SHA:-}" || "${CI:-}" == "true") ]]; then
  resolved_base=""
  current_head=$(git rev-parse HEAD)
  if [[ -n "${CHANGED_BASE_SHA:-}" &&
    "$CHANGED_BASE_SHA" != "0000000000000000000000000000000000000000" ]]; then
    resolved_base=$(git merge-base "$CHANGED_BASE_SHA" HEAD 2> /dev/null || true)
    if [[ "$resolved_base" == "$current_head" ]]; then
      resolved_base=""
    fi
  fi
  if [[ -z "$resolved_base" ]]; then
    resolved_base=$(resolve_origin_default_base || true)
  fi
  if [[ -z "$resolved_base" ]]; then
    echo "Could not resolve a trustworthy CI comparison base." >&2
    echo "Fetch origin's default branch or pass --base explicitly." >&2
    exit 2
  fi
  BASE=$resolved_base
fi

if [[ "$ALL" == false ]] && ! git rev-parse --verify --quiet "$BASE^{commit}" > /dev/null; then
  echo "Comparison base does not resolve to a commit: $BASE" >&2
  exit 2
fi

if [[ "$FIX" == true ]]; then
  command -v cargo > /dev/null || {
    echo "Required tool not on PATH: cargo" >&2
    exit 2
  }
  if [[ -n "$SNAPSHOT_DIR" ]]; then
    for tool in diff cmp; do
      command -v "$tool" > /dev/null || {
        echo "Required tool not on PATH: $tool" >&2
        exit 2
      }
    done
  fi
elif [[ -n "$SNAPSHOT_DIR" ]]; then
  echo "--snapshot-dir requires --fix" >&2
  exit 2
fi

# Convert an ISO-8601 UTC timestamp to epoch seconds with GNU or BSD date.
# Fractional seconds are trimmed because BSD date cannot parse them.
iso_to_epoch() {
  local iso=${1:0:19}
  if [[ "$DATE_KIND" == gnu ]]; then
    date -u -d "$iso" +%s 2> /dev/null
  else
    date -j -u -f '%Y-%m-%dT%H:%M:%S' "$iso" +%s 2> /dev/null
  fi
}

# Render epoch seconds as an ISO-8601 UTC timestamp with GNU or BSD date.
epoch_to_iso() {
  if [[ "$DATE_KIND" == gnu ]]; then
    date -u -d "@$1" +%Y-%m-%dT%H:%M:%SZ 2> /dev/null
  else
    date -u -r "$1" +%Y-%m-%dT%H:%M:%SZ 2> /dev/null
  fi
}

# Read a scalar from a Cargo.toml table, matching the parsing style used by
# scripts/cargo-tool-version.sh.
read_metadata() {
  local table=$1 key=$2
  [[ -f "$CARGO_TOML" ]] || return 0
  awk -v table="[$table]" -v key="$key" '
    $0 == table { in_section=1; next }
    /^\[/ { in_section=0 }
    in_section && $1 == key { gsub(/[" ]/, "", $3); print $3; exit }
  ' "$CARGO_TOML"
}

# Report the allowed version for a crate, empty when it is not allowlisted.
allowed_version() {
  read_metadata "workspace.metadata.cooldown.allow" "$1"
}

# Succeed when audits.toml certifies this exact version of the crate, either as
# a full-version audit or as the target of a delta audit.
has_audit() {
  local crate=$1 version=$2
  [[ -f "$AUDITS" ]] || return 1
  awk -v header="[[audits.${crate}]]" -v ver="$version" '
    $0 == header { in_block=1; next }
    /^\[/ { in_block=0 }
    in_block && $0 == "version = \"" ver "\"" { found=1; exit }
    in_block && index($0, " -> " ver "\"") > 0 && $1 == "delta" { found=1; exit }
    END { exit !found }
  ' "$AUDITS"
}

# An entry the diff itself added to the database is not yet trusted; the
# registry must confirm its date before the gate passes.
is_new_db_key() {
  [[ -n "$new_db_keys" ]] || return 1
  grep -Fxq -- "$1" <<< "$new_db_keys"
}

# Compare two publication timestamps by epoch so registry formatting changes
# such as offsets or fractional seconds do not read as disagreements.
dates_agree() {
  local left_secs right_secs
  left_secs=$(iso_to_epoch "$1") || left_secs=""
  right_secs=$(iso_to_epoch "$2") || right_secs=""
  [[ -n "$left_secs" && -n "$right_secs" && "$left_secs" == "$right_secs" ]]
}

# Fetch a version's publication date from crates.io. On failure, records the
# diagnostic and returns nonzero; the caller must skip or fail the entry.
fetch_published() {
  local name=$1 version=$2

  lookup_url="https://crates.io/api/v1/crates/${name}/${version}"
  printf 'Looking up %s %s: %s\n' "$name" "$version" "$lookup_url" >&2
  if lookup_json=$(curl -fsSL \
    --retry 3 \
    --retry-all-errors \
    --retry-max-time 60 \
    --max-time "$TIMEOUT" \
    -A "nautilus-engineering-cargo-cooldown/1.0" \
    "$lookup_url"); then
    :
  else
    lookup_status=$?
    printf '%-32s %-14s LOOKUP FAILED\n' "$name" "$version"
    lookup_lines+=("${name} ${version}: registry request failed (curl exit ${lookup_status}, ${lookup_url})")
    return 1
  fi
  lookup_published=$(printf '%s' "$lookup_json" | jq -r '.version.created_at // empty')
  if [[ -z "$lookup_published" ]]; then
    printf '%-32s %-14s NO DATE FIELD\n' "$name" "$version"
    parse_lines+=("${name} ${version}: no created_at in response")
    return 1
  fi
}

# Verify database entries the diff added even when no lockfile bump selected
# them as candidates; otherwise a database-only commit could plant an
# unverified date that later diffs trust.
verify_new_db_entries() {
  local new_key new_name new_version recorded_date

  [[ -n "$new_db_keys" ]] || return 0
  while IFS= read -r new_key; do
    [[ -n "$new_key" ]] || continue
    new_name=${new_key%@*}
    new_version=${new_key#*@}
    if grep -Fxq -- "${new_name} ${new_version}" <<< "$candidates"; then
      continue
    fi
    recorded_date=$(awk -F'\t' -v key="$new_key" \
      '$1 == key { print $2; exit }' <<< "$recorded_new_entries")
    if ! fetch_published "$new_name" "$new_version"; then
      continue
    fi
    if ! dates_agree "$lookup_published" "$recorded_date"; then
      mismatch_lines+=("${new_name} ${new_version}: crates.io ${lookup_published}, database ${recorded_date}")
    fi
  done <<< "$new_db_keys"
}

if [[ "$DAYS_EXPLICIT" == false ]]; then
  DAYS=$(read_metadata "workspace.metadata.cooldown" "days")
  if [[ -z "$DAYS" ]]; then
    echo "Cooldown days missing from [workspace.metadata.cooldown] in $CARGO_TOML" >&2
    exit 2
  fi
fi

if ! [[ "$DAYS" =~ ^[1-9][0-9]*$ ]] || ((DAYS < 1 || DAYS > 365)); then
  echo "Cooldown days must be an integer from 1 to 365 without leading zeros, received: $DAYS" >&2
  exit 2
fi
if ! [[ "$TIMEOUT" =~ ^[1-9][0-9]*$ ]] || ((TIMEOUT < 1 || TIMEOUT > 300)); then
  echo "Request timeout must be an integer from 1 to 300 without leading zeros, received: $TIMEOUT" >&2
  exit 2
fi

# A full check re-verifies database entries absent at a trusted revision. A
# shallow CI checkout cannot resolve the configured revision, so it falls back
# to the recorded dates that the full-history pre-commit job verifies.
ALL_BASE=false
if [[ "$ALL" == true && "$UPDATE_DB" == false ]]; then
  if [[ "$BASE_EXPLICIT" == false ]]; then
    BASE=$(read_metadata "workspace.metadata.cooldown" "trusted-base")
  fi
  if [[ -n "$BASE" ]]; then
    if git rev-parse --verify --quiet "$BASE^{commit}" > /dev/null; then
      ALL_BASE=true
    elif [[ "$BASE_EXPLICIT" == false && "$(git rev-parse --is-shallow-repository)" == true ]]; then
      echo "NOTE: trusted base ${BASE} is not in this shallow checkout; recorded dates are trusted."
    else
      echo "Trusted base does not resolve to a commit: $BASE" >&2
      echo "Fetch it, or pass --base with a trusted revision." >&2
      exit 2
    fi
  fi
fi

if [[ "$AUDITS_EXPLICIT" == false ]]; then
  audit_count=0
  for candidate in .supply-chain/audits.toml supply-chain/audits.toml; do
    if [[ -f "$candidate" ]]; then
      AUDITS=$candidate
      audit_count=$((audit_count + 1))
    fi
  done
  if ((audit_count > 1)); then
    echo "Both supported cargo-vet audit paths exist; pass --audits explicitly." >&2
    exit 2
  fi
  AUDITS=${AUDITS:-.supply-chain/audits.toml}
elif [[ ! -f "$AUDITS" ]]; then
  echo "Cargo-vet audits file not found: $AUDITS" >&2
  exit 2
fi

if [[ "$DB_EXPLICIT" == false ]]; then
  db_count=0
  for candidate in .supply-chain/crate-dates.json supply-chain/crate-dates.json; do
    if [[ -f "$candidate" ]]; then
      DB=$candidate
      db_count=$((db_count + 1))
    fi
  done
  if ((db_count > 1)); then
    echo "Both supported cooldown database paths exist; pass --db explicitly." >&2
    exit 2
  fi
  DB=${DB:-.supply-chain/crate-dates.json}
fi

if ((${#LOCKS[@]} == 0)); then
  while IFS= read -r -d '' tracked_path; do
    if [[ "$tracked_path" == "Cargo.lock" || "$tracked_path" == */Cargo.lock ]]; then
      LOCKS+=("$tracked_path")
    fi
  done < <(git ls-files -z)
fi

if ((${#LOCKS[@]} == 0)); then
  echo "No tracked Cargo.lock files found; pass --lock for an untracked lockfile." >&2
  exit 2
fi

validate_lock_path() {
  local lock=$1 component current="" seen

  if [[ -z "$lock" || "$lock" == /* || "$lock" == *\\* || "$lock" == *$'\n'* ]]; then
    echo "Cargo lock path must be a repository-relative POSIX path: $lock" >&2
    return 1
  fi
  IFS='/' read -r -a components <<< "$lock"
  for component in "${components[@]}"; do
    if [[ -z "$component" || "$component" == "." || "$component" == ".." ]]; then
      echo "Cargo lock path contains an unsafe component: $lock" >&2
      return 1
    fi
    current=${current:+${current}/}${component}
    if [[ -L "$current" ]]; then
      echo "Cargo lock path must not traverse a symlink: $lock" >&2
      return 1
    fi
  done
  if [[ "${components[${#components[@]} - 1]}" != "Cargo.lock" ]]; then
    echo "Cargo lock path must end in Cargo.lock: $lock" >&2
    return 1
  fi
  if [[ ! -f "$lock" ]]; then
    echo "Lock file not found: $lock" >&2
    return 1
  fi
  for seen in "${VALIDATED_LOCKS[@]:-}"; do
    if [[ "$seen" == "$lock" ]]; then
      echo "Cargo lock path was supplied more than once: $lock" >&2
      return 1
    fi
  done
  VALIDATED_LOCKS+=("$lock")
}

VALIDATED_LOCKS=()
for lock in "${LOCKS[@]}"; do
  validate_lock_path "$lock" || exit 2
done
LOCKS=("${VALIDATED_LOCKS[@]}")

validate_db_path() {
  local component current=""

  if [[ -z "$DB" || "$DB" == /* || "$DB" == *\\* || "$DB" == *$'\n'* ]]; then
    echo "Cooldown database path must be a repository-relative POSIX path: $DB" >&2
    return 1
  fi
  IFS='/' read -r -a components <<< "$DB"
  for component in "${components[@]}"; do
    if [[ -z "$component" || "$component" == "." || "$component" == ".." ]]; then
      echo "Cooldown database path contains an unsafe component: $DB" >&2
      return 1
    fi
    current=${current:+${current}/}${component}
    if [[ -L "$current" ]]; then
      echo "Cooldown database path must not traverse a symlink: $DB" >&2
      return 1
    fi
  done
  if [[ -e "$DB" && ! -f "$DB" ]]; then
    echo "Cooldown database path is not a regular file: $DB" >&2
    return 1
  fi
}

validate_db_path || exit 2

manifest_for_lock() {
  local lock=$1 lock_dir
  lock_dir=$(dirname "$lock")
  if [[ "$lock_dir" == "." ]]; then
    printf '%s\n' "$CARGO_TOML"
  else
    printf '%s/Cargo.toml\n' "$lock_dir"
  fi
}

validate_lock_manifests() {
  local lock manifest

  for lock in "${LOCKS[@]}"; do
    manifest=$(manifest_for_lock "$lock")
    if [[ ! -f "$manifest" ]]; then
      echo "Cargo manifest not found for $lock: $manifest" >&2
      return 1
    fi
    if ! cargo metadata \
      --manifest-path "$manifest" \
      --locked \
      --format-version 1 > /dev/null; then
      echo "Cargo metadata validation failed for $manifest" >&2
      return 1
    fi
  done
}

if ! now_secs=$(date -u +%s); then
  echo "Could not read the current time from date" >&2
  exit 2
fi
cutoff_secs=$((now_secs - DAYS * 86400))
if ! cutoff_iso=$(epoch_to_iso "$cutoff_secs"); then
  echo "Neither GNU nor BSD date could format a timestamp" >&2
  exit 2
fi
if ! now_iso=$(epoch_to_iso "$now_secs"); then
  echo "Neither GNU nor BSD date could format a timestamp" >&2
  exit 2
fi

cache_fingerprint=""
if [[ -n "$CACHE" ]]; then
  if command -v sha256sum > /dev/null; then
    hash_command=(sha256sum)
  elif command -v shasum > /dev/null; then
    hash_command=(shasum -a 256)
  else
    echo "Full-check caching requires sha256sum or shasum" >&2
    exit 2
  fi
  cache_inputs=("$SCRIPT_PATH" "$CARGO_TOML" "${LOCKS[@]}")
  if [[ -f "$AUDITS" ]]; then
    cache_inputs+=("$AUDITS")
  fi
  if [[ -f "$DB" ]]; then
    cache_inputs+=("$DB")
  fi
  cache_fingerprint=$(
    {
      printf '%s\n' "$DAYS"
      "${hash_command[@]}" "${cache_inputs[@]}"
      if [[ "$ALL_BASE" == true ]]; then
        for path in "$DB" "${LOCKS[@]}"; do
          printf 'trusted-base %s %s\n' "$path" \
            "$(git rev-parse --verify --quiet "${BASE}:${path}" || echo absent)"
        done
      fi
    } |
      "${hash_command[@]}" | awk '{print $1}'
  )
  if [[ -f "$CACHE" ]] && jq -e --arg fingerprint "$cache_fingerprint" --argjson now "$now_secs" '
    .fingerprint == $fingerprint and
    (.checked_at | type == "number") and .checked_at <= $now
  ' "$CACHE" > /dev/null 2>&1; then
    echo "Cargo cooldown full-check cache matches locks, policy, audits, and database"
    exit 0
  fi
fi

save_cache() (
  local temporary
  [[ -n "$CACHE" ]] || return 0
  mkdir -p "$(dirname "$CACHE")" || exit 2
  temporary=$(mktemp "${CACHE}.XXXXXX") || exit 2
  trap 'rm -f "$temporary"' EXIT
  if ! jq -n --arg fingerprint "$cache_fingerprint" --argjson now "$now_secs" \
    '{fingerprint: $fingerprint, checked_at: $now}' > "$temporary"; then
    exit 2
  fi
  mv "$temporary" "$CACHE" || exit 2
)

# Rebuild the publication-date database from the dates this run resolved. A
# selected --lock subset merges instead, so entries owned by other lockfiles
# survive. Pruning runs only in the full-scope case.
write_database() (
  local previous_keys="" previous_entries="{}" resolved_entries final_entries
  local previous_canonical final_canonical recorded_count pruned_count temporary

  if [[ -f "$DB" ]]; then
    previous_keys=$(jq -r '.entries // {} | keys[]?' "$DB" 2> /dev/null | LC_ALL=C sort || true)
    previous_entries=$(jq '.entries // {}' "$DB" 2> /dev/null) || previous_entries="{}"
  fi

  resolved_entries=$(printf '%s' "$resolved_dates" | jq -Rn '
    [inputs | select(length > 0)] |
    map(split("|")) |
    map({key: (.[0] + "@" + .[1]), value: {published: .[2], verified_at: .[3]}}) |
    from_entries
  ')

  if [[ "$LOCKS_EXPLICIT" == true ]]; then
    final_entries=$(jq -n \
      --argjson previous "$previous_entries" \
      --argjson resolved "$resolved_entries" \
      '$previous * $resolved')
  else
    final_entries=$resolved_entries
  fi

  previous_canonical=$(jq -cS '{schema: 1, entries: .}' <<< "$previous_entries")
  final_canonical=$(jq -cS '{schema: 1, entries: .}' <<< "$final_entries")

  recorded_count=$(jq 'length' <<< "$final_entries")
  if [[ "$LOCKS_EXPLICIT" == false && -n "$previous_keys" ]]; then
    pruned_count=$(LC_ALL=C comm -23 \
      <(printf '%s\n' "$previous_keys") \
      <(jq -r 'keys[]?' <<< "$final_entries" | LC_ALL=C sort) |
      awk 'NF { count++ } END { print count + 0 }')
  else
    pruned_count=0
  fi

  if [[ "$previous_canonical" == "$final_canonical" ]]; then
    echo "Cooldown database already matches the resolved registry versions"
    return 0
  fi

  mkdir -p "$(dirname "$DB")" || {
    echo "Could not create the cooldown database directory: $(dirname "$DB")" >&2
    return 2
  }
  temporary=$(mktemp "${DB}.XXXXXX") || {
    echo "Could not stage the cooldown database write: ${DB}" >&2
    return 2
  }
  trap 'rm -f "$temporary"' EXIT
  if ! jq -S '{schema: 1, entries: .}' <<< "$final_entries" > "$temporary"; then
    echo "Could not render the cooldown database" >&2
    exit 2
  fi
  mv "$temporary" "$DB" || {
    echo "Could not replace the cooldown database: ${DB}" >&2
    exit 2
  }

  printf 'Recorded %s publication date(s) in %s\n' "$recorded_count" "$DB"
  if ((pruned_count > 0)); then
    printf 'Pruned stale entries absent from every tracked lock: %s\n' "$pruned_count"
  fi
)

# Print a lockfile without carriage returns so a CRLF checkout parses like LF.
read_lock() {
  tr -d '\r' < "$1"
}

# Print each registry package of the lockfile on stdin as name|version|source.
lock_registry_entries() {
  awk '
    /^\[\[package\]\]/ { name=""; version=""; next }
    /^name = "/ {
      name=$0
      sub(/^name = "/, "", name)
      sub(/"$/, "", name)
      next
    }
    /^version = "/ {
      version=$0
      sub(/^version = "/, "", version)
      sub(/"$/, "", version)
      next
    }
    /^source = "(registry|sparse)\+/ && name != "" && version != "" {
      source=$0
      sub(/^source = "/, "", source)
      sub(/"$/, "", source)
      print name "|" version "|" source
    }
  '
}

candidates=""
candidate_entries=""
unsupported_registry=""
for lock in "${LOCKS[@]}"; do
  # A lock absent from the base, such as an untracked file, has no diff, so
  # every version it resolves is new.
  if [[ "$ALL" == true ]] || ! git cat-file -e "${BASE}:${lock}" 2> /dev/null; then
    lock_diff=$(read_lock "$lock" | sed 's/^/+/')
  else
    lock_diff=$(git --no-pager diff --no-color --no-ext-diff --no-textconv --text --unified=3 "$BASE" -- "$lock" |
      tr -d '\r')
  fi
  if [[ "$FIX" == true && -n "$SNAPSHOT_DIR" ]]; then
    previous_lock="${SNAPSHOT_DIR}/${lock}"
    if [[ ! -f "$previous_lock" ]]; then
      echo "Lock snapshot not found: $previous_lock" >&2
      exit 2
    fi
    snapshot_status=0
    if previous_content=$(read_lock "$previous_lock") && current_content=$(read_lock "$lock"); then
      snapshot_diff=$(diff -u <(printf '%s\n' "$previous_content") <(printf '%s\n' "$current_content")) ||
        snapshot_status=$?
    else
      snapshot_status=2
    fi
    if ((snapshot_status > 1)); then
      echo "Could not compare $lock with its pre-update snapshot" >&2
      exit 2
    fi
    lock_diff+=$'\n'"$snapshot_diff"
  fi

  # Walk the unified diffs. Emit each changed registry identity with its source
  # so packages sharing a name and version remain distinct.
  bumped=$(printf '%s\n' "$lock_diff" | awk '
    /^@@/ { name=""; version=""; changed=0; next }
    /^[+ -]\[\[package\]\]/ {
      name=""
      version=""
      changed=substr($0, 1, 1) == "+"
      next
    }
    /^\+name = "/ {
      name=$0
      sub(/^\+name = "/, "", name)
      sub(/"$/, "", name)
      changed=1
      next
    }
    /^[ -]name = "/ {
      name=$0
      sub(/^[ -]name = "/, "", name)
      sub(/"$/, "", name)
      next
    }
    /^\+version = "/ && name != "" {
      version=$0
      sub(/^\+version = "/, "", version)
      sub(/"$/, "", version)
      changed=1
      next
    }
    /^ version = "/ {
      version=$0
      sub(/^ version = "/, "", version)
      sub(/"$/, "", version)
      next
    }
    /^[+ ]source = "(registry|sparse)\+/ && name != "" && version != "" {
      source=$0
      sub(/^[+ ]source = "/, "", source)
      sub(/"$/, "", source)
      if (substr($0, 1, 1) == "+") changed=1
      if (changed) print name "|" version "|" source
    }
  ')
  [[ -n "$bumped" ]] || continue

  registry_entries=$(read_lock "$lock" | lock_registry_entries)

  while IFS='|' read -r entry_name entry_version source; do
    [[ -n "$entry_name" ]] || continue
    if ! grep -Fqx "${entry_name}|${entry_version}|${source}" <<< "$registry_entries"; then
      continue
    fi
    case "$source" in
      registry+https://github.com/rust-lang/crates.io-index | \
        registry+sparse+https://index.crates.io/ | \
        sparse+https://index.crates.io/)
        candidates+="${entry_name} ${entry_version}"$'\n'
        candidate_entries+="${lock}|${entry_name}|${entry_version}"$'\n'
        ;;
      *)
        unsupported_registry+="${entry_name} ${entry_version} in ${lock}: ${source}"$'\n'
        ;;
    esac
  done <<< "$bumped"
done

# One crate version can appear in several locks; check it once.
candidates=$(printf '%s' "$candidates" | awk 'NF' | sort -u)
candidate_entries=$(printf '%s' "$candidate_entries" | awk 'NF' | sort -u)
unsupported_registry=$(printf '%s' "$unsupported_registry" | awk 'NF' | sort -u)
resolved_dates=""

fresh_lines=()
fresh_versions=()
unaudited_lines=()
lookup_lines=()
parse_lines=()
allowed_lines=()
mismatch_lines=()
unrecorded_lines=()
database_date_count=0
registry_date_count=0

if [[ -n "$unsupported_registry" ]]; then
  unsupported_count=$(printf '%s\n' "$unsupported_registry" | wc -l | tr -d '[:space:]')
  echo "FAIL: ${unsupported_count} changed crate version(s) use unsupported registry sources:"
  while IFS= read -r line; do
    echo "  - ${line}"
  done <<< "$unsupported_registry"
  echo "  Cooldown age cannot be verified outside crates.io."
  exit 1
fi

db_valid=false
if [[ -f "$DB" ]]; then
  if jq -e 'type == "object" and ((.entries // {}) | type == "object")' "$DB" > /dev/null 2>&1; then
    db_valid=true
  else
    echo "WARN: ${DB} is not a valid cooldown database; using registry lookups" >&2
  fi
fi

recorded=""
if [[ "$db_valid" == true && -n "$candidates" ]]; then
  recorded=$(printf '%s\n' "$candidates" | jq -rRn --slurpfile db "$DB" '
    ($db[0].entries // {}) as $entries |
    [inputs | select(length > 0)] |
    .[] |
    split(" ") as $parts |
    ($parts[0] + "@" + $parts[1]) as $key |
    select($entries[$key].published | type == "string") |
    $key + "\t" + $entries[$key].published + "\t" + ($entries[$key].verified_at // "")
  ')
fi

# Entries added to a database that already exists at the comparison base must be
# re-verified. A database absent from the base is a seed: re-verify only
# versions the lockfile diff also introduces, so adopting a reviewed date
# database does not repeat a registry lookup for every recorded version.
new_db_keys=""
if [[ "$db_valid" == true && ("$ALL" == false || "$ALL_BASE" == true) ]]; then
  db_keys_now=$(jq -r '.entries // {} | keys[]?' "$DB" | LC_ALL=C sort)
  if [[ -n "$db_keys_now" ]]; then
    db_present_at_base=false
    db_keys_base=""
    if db_keys_content=$(git show "${BASE}:${DB}" 2> /dev/null); then
      db_present_at_base=true
      db_keys_base=$(printf '%s' "$db_keys_content" |
        jq -r '.entries // {} | keys[]?' 2> /dev/null | LC_ALL=C sort || true)
    fi
    if [[ "$db_present_at_base" == true ]]; then
      if [[ -n "$db_keys_base" ]]; then
        new_db_keys=$(LC_ALL=C comm -23 \
          <(printf '%s\n' "$db_keys_now") \
          <(printf '%s\n' "$db_keys_base"))
      else
        new_db_keys=$db_keys_now
      fi
    elif [[ -n "$candidates" ]]; then
      introduced=$candidates
      # A full check selects every resolved version, so the seed rule narrows
      # to versions the trusted base did not resolve.
      if [[ "$ALL_BASE" == true ]]; then
        introduced=$(LC_ALL=C comm -23 \
          <(printf '%s\n' "$candidates" | LC_ALL=C sort -u) \
          <(for lock in "${LOCKS[@]}"; do
            { git show "${BASE}:${lock}" 2> /dev/null || true; } | tr -d '\r' | lock_registry_entries
          done | awk -F'|' '{ print $1 " " $2 }' | LC_ALL=C sort -u))
      fi
      new_db_keys=$(LC_ALL=C comm -12 \
        <(printf '%s\n' "$db_keys_now") \
        <(printf '%s\n' "$introduced" | awk 'NF { print $1 "@" $2 }' | LC_ALL=C sort -u))
    fi
  fi
fi

recorded_new_entries=""
if [[ -n "$new_db_keys" ]]; then
  recorded_new_entries=$(printf '%s\n' "$new_db_keys" | jq -rRn --slurpfile db "$DB" '
    ($db[0].entries // {}) as $entries |
    [inputs | select(length > 0)] |
    .[] |
    select($entries[.].published | type == "string") |
    . + "\t" + $entries[.].published
  ')
fi

verify_new_db_entries

if [[ -z "$candidates" ]]; then
  if [[ "$ALL" == true ]]; then
    echo "No resolved registry crate versions"
  elif ((${#lookup_lines[@]} == 0 && ${#parse_lines[@]} == 0 && ${#mismatch_lines[@]} == 0)); then
    printf 'No new registry crate versions vs %s.\n' "$BASE"
    if [[ "$FIX" == true ]]; then
      validate_lock_manifests
      echo "No cooldown rollback required"
      echo "Cargo cooldown repair complete"
    fi
    exit 0
  fi
fi

count=$(printf '%s\n' "$candidates" | awk 'NF { count++ } END { print count + 0 }')
if ((count > 0)); then
  if [[ "$ALL" == true ]]; then
    printf 'Checking %s resolved crate version(s) against %s-day cooldown\n' "$count" "$DAYS"
  else
    echo "Checking ${count} bumped crate version(s) against ${DAYS}-day cooldown"
  fi
  echo "Cutoff: ${cutoff_iso}"
  echo

  printf '%-32s %-14s %-22s %s\n' "crate" "version" "published" "age"
  printf -- '-%.0s' {1..82}
  printf '\n'
fi

while IFS=' ' read -r name version; do
  [[ -z "$name" ]] && continue
  key="${name}@${version}"
  recorded_pair=""
  if [[ -n "$recorded" ]]; then
    recorded_pair=$(awk -F'\t' -v key="$key" '$1 == key { print $2 "\t" $3; exit }' <<< "$recorded")
  fi
  published=""
  verified_at=""
  if [[ -n "$recorded_pair" ]] && ! is_new_db_key "$key"; then
    published=${recorded_pair%%$'\t'*}
    verified_at=${recorded_pair#*$'\t'}
    database_date_count=$((database_date_count + 1))
  else
    if ! fetch_published "$name" "$version"; then
      continue
    fi
    published=$lookup_published
    registry_date_count=$((registry_date_count + 1))
    verified_at=$now_iso
    if [[ -n "$recorded_pair" ]]; then
      recorded_published=${recorded_pair%%$'\t'*}
      if ! dates_agree "$published" "$recorded_published"; then
        mismatch_lines+=("${name} ${version}: crates.io ${published}, database ${recorded_published}")
      fi
    else
      unrecorded_lines+=("${name} ${version}")
    fi
  fi
  if ! pub_secs=$(iso_to_epoch "$published"); then
    printf '%-32s %-14s UNPARSABLE DATE\n' "$name" "$version"
    parse_lines+=("${name} ${version}: could not parse ${published}")
    continue
  fi
  age_days=$(((now_secs - pub_secs) / 86400))
  flag=""
  if ((pub_secs > cutoff_secs)); then
    if [[ "$(allowed_version "$name")" == "$version" ]]; then
      if has_audit "$name" "$version"; then
        flag="  ** FRESH (allowed, audited)"
        allowed_lines+=("${name} ${version}")
      else
        flag="  ** FRESH (allowed, NO AUDIT)"
        unaudited_lines+=("${name} ${version}")
      fi
    else
      flag="  ** FRESH"
      fresh_lines+=("${name} ${version} (published ${published})")
      fresh_versions+=("${name} ${version}")
    fi
  fi
  printf '%-32s %-14s %-22s %sd%s\n' "$name" "$version" "${published:0:19}" "$age_days" "$flag"
  resolved_dates+="${name}|${version}|${published}|${verified_at}"$'\n'
done <<< "$candidates"

if ((count > 0)); then
  echo
fi
if ((database_date_count + registry_date_count > 0)); then
  printf 'Publication dates: %s from the cooldown database, %s from crates.io\n' \
    "$database_date_count" "$registry_date_count"
fi

exit_code=0

if ((${#lookup_lines[@]} > 0)); then
  echo "FAIL: ${#lookup_lines[@]} crate(s) could not be reached on crates.io:"
  for line in "${lookup_lines[@]}"; do
    echo "  - ${line}"
  done
  if [[ "$ALL" == true ]]; then
    echo "  Retry with the registry reachable."
  else
    echo "  Retry with the registry reachable, or use SKIP=cargo-cooldown to bypass the gate."
  fi
  exit_code=1
fi

if ((${#parse_lines[@]} > 0)); then
  echo "FAIL: ${#parse_lines[@]} crate(s) returned a release date this host could not read:"
  for line in "${parse_lines[@]}"; do
    echo "  - ${line}"
  done
  exit_code=1
fi

if ((${#mismatch_lines[@]} > 0)); then
  echo "FAIL: ${#mismatch_lines[@]} database date(s) disagree with crates.io:"
  for line in "${mismatch_lines[@]}"; do
    echo "  - ${line}"
  done
  echo "  Restore ${DB} from a trusted revision, or remove the disagreeing entries and rerun --update-db with the registry reachable to record them again."
  exit_code=1
fi

if ((${#unaudited_lines[@]} > 0)); then
  echo "FAIL: ${#unaudited_lines[@]} allowed crate(s) missing a cargo-vet audit:"
  for line in "${unaudited_lines[@]}"; do
    echo "  - ${line}"
  done
  echo "  Review the published delta with 'cargo vet diff <crate> <old> <new>',"
  echo "  then record it in ${AUDITS}."
  exit_code=1
fi

if ((${#fresh_lines[@]} > 0)) && [[ "$FIX" == false ]]; then
  echo "FAIL: ${#fresh_lines[@]} crate(s) within the ${DAYS}-day cooldown:"
  for line in "${fresh_lines[@]}"; do
    echo "  - ${line}"
  done
  echo "  Hold the bump, or allow it in Cargo.toml"
  echo "  [workspace.metadata.cooldown.allow] with a matching audit."
  exit_code=1
fi

if ((exit_code != 0)); then
  exit "$exit_code"
fi

if [[ "$FIX" == false ]]; then
  if ((${#allowed_lines[@]} > 0)); then
    echo "OK: ${#allowed_lines[@]} audited exception(s) inside the ${DAYS}-day cooldown:"
    for line in "${allowed_lines[@]}"; do
      echo "  - ${line}"
    done
  elif ((count > 0)); then
    echo "OK: all ${count} bumped crate(s) are at least ${DAYS} days old."
  fi
  if ((${#unrecorded_lines[@]} > 0)) && [[ "$UPDATE_DB" == false ]]; then
    echo
    echo "NOTE: ${#unrecorded_lines[@]} checked version(s) are not recorded in ${DB}."
    echo "  Record them for offline checks with: bash ${SCRIPT_PATH} --update-db"
    echo "  Commit the updated database so later checks trust it without network."
  fi
  if [[ "$UPDATE_DB" == true ]]; then
    write_database
  fi
  save_cache
  exit 0
fi

if ((${#fresh_versions[@]} == 0)); then
  validate_lock_manifests
  if ((${#allowed_lines[@]} > 0)); then
    echo "OK: ${#allowed_lines[@]} audited exception(s) inside the ${DAYS}-day cooldown:"
    for line in "${allowed_lines[@]}"; do
      echo "  - ${line}"
    done
  else
    echo "OK: all ${count} bumped crate(s) are at least ${DAYS} days old."
  fi
  echo "No cooldown rollback required"
  echo "Cargo cooldown repair complete"
  exit 0
fi

is_fresh_version() {
  local wanted_name=$1 wanted_version=$2 fresh
  for fresh in "${fresh_versions[@]}"; do
    if [[ "$fresh" == "$wanted_name $wanted_version" ]]; then
      return 0
    fi
  done
  return 1
}

package_versions() {
  local lock=$1 target=$2
  read_lock "$lock" | awk -v target="$target" '
    /^\[\[package\]\]/ { name=""; next }
    /^name = "/ {
      name=$0
      sub(/^name = "/, "", name)
      sub(/"$/, "", name)
      next
    }
    /^version = "/ && name == target {
      version=$0
      sub(/^version = "/, "", version)
      sub(/"$/, "", version)
      print version
    }
  ' | sort -u
}

versions_removed_from_lock() {
  local previous_lock=$1 lock=$2 name=$3
  local previous_versions current_versions version
  previous_versions=$(package_versions "$previous_lock" "$name")
  current_versions=$(package_versions "$lock" "$name")
  while IFS= read -r version; do
    [[ -n "$version" ]] || continue
    if ! grep -Fxq "$version" <<< "$current_versions"; then
      printf '%s\n' "$version"
    fi
  done <<< "$previous_versions"
}

versions_removed_from_base() {
  local lock=$1 name=$2
  git --no-pager diff --no-color --no-ext-diff --no-textconv --text --unified=3 "$BASE" -- "$lock" |
    tr -d '\r' |
    awk -v target="$name" '
    /^[+ -]\[\[package\]\]/ { name=""; next }
    /^[+ -]name = "/ {
      name=$0
      sub(/^[+ -]name = "/, "", name)
      sub(/"$/, "", name)
      next
    }
    /^-version = "/ && name == target {
      version=$0
      sub(/^-version = "/, "", version)
      sub(/"$/, "", version)
      print version
    }
  ' | sort -u
}

fresh_versions_for_lock_name() {
  local wanted_lock=$1 wanted_name=$2
  local entry_lock name version
  while IFS='|' read -r entry_lock name version; do
    [[ "$entry_lock" == "$wanted_lock" && "$name" == "$wanted_name" ]] || continue
    if is_fresh_version "$name" "$version"; then
      printf '%s\n' "$version"
    fi
  done <<< "$candidate_entries"
}

package_version_occurrences() {
  local lock=$1 target_name=$2 target_version=$3
  read_lock "$lock" | awk -v target_name="$target_name" -v target_version="$target_version" '
    /^\[\[package\]\]/ {
      if (name == target_name && version == target_version) count++
      name=""
      version=""
      next
    }
    /^name = "/ {
      name=$0
      sub(/^name = "/, "", name)
      sub(/"$/, "", name)
      next
    }
    /^version = "/ {
      version=$0
      sub(/^version = "/, "", version)
      sub(/"$/, "", version)
    }
    END {
      if (name == target_name && version == target_version) count++
      print count + 0
    }
  '
}

package_identities() {
  local lock=$1
  read_lock "$lock" | awk '
    function emit() {
      if (name != "" && version != "") print name "|" version "|" source
    }
    /^\[\[package\]\]/ {
      emit()
      name=""
      version=""
      source=""
      next
    }
    /^name = "/ {
      name=$0
      sub(/^name = "/, "", name)
      sub(/"$/, "", name)
      next
    }
    /^version = "/ {
      version=$0
      sub(/^version = "/, "", version)
      sub(/"$/, "", version)
      next
    }
    /^source = "/ {
      source=$0
      sub(/^source = "/, "", source)
      sub(/"$/, "", source)
    }
    END { emit() }
  ' | LC_ALL=C sort
}

repair_locks=()
repair_names=()
repair_new_versions=()
repair_old_versions=()
repair_manifests=()
repair_errors=()

while IFS='|' read -r lock name new_version; do
  [[ -n "$lock" ]] || continue
  is_fresh_version "$name" "$new_version" || continue

  fresh_new_versions=$(fresh_versions_for_lock_name "$lock" "$name" | sort -u)
  first_new_version=$(printf '%s\n' "$fresh_new_versions" | awk 'NF { print; exit }')
  [[ "$new_version" == "$first_new_version" ]] || continue
  new_count=$(printf '%s\n' "$fresh_new_versions" | awk 'NF { count++ } END { print count + 0 }')
  if [[ "$new_count" != "1" ]]; then
    repair_errors+=("${name} in ${lock}: ${new_count} fresh versions have no unique rollback pairing")
    continue
  fi
  identity_count=$(package_version_occurrences "$lock" "$name" "$new_version")
  if [[ "$identity_count" != "1" ]]; then
    repair_errors+=("${name} ${new_version} in ${lock}: ${identity_count} package identities are ambiguous")
    continue
  fi

  manifest=$(manifest_for_lock "$lock")
  if [[ ! -f "$manifest" ]]; then
    repair_errors+=("${name} ${new_version} in ${lock}: missing ${manifest}")
    continue
  fi

  if [[ -n "$SNAPSHOT_DIR" ]]; then
    previous_lock="${SNAPSHOT_DIR}/${lock}"
    if [[ ! -f "$previous_lock" ]]; then
      repair_errors+=("${name} ${new_version} in ${lock}: missing snapshot ${previous_lock}")
      continue
    fi
    if package_versions "$previous_lock" "$name" | grep -Fx "$new_version" > /dev/null; then
      old_versions=$(versions_removed_from_base "$lock" "$name")
    else
      old_versions=$(versions_removed_from_lock "$previous_lock" "$lock" "$name")
    fi
  else
    old_versions=$(versions_removed_from_base "$lock" "$name")
  fi
  old_count=$(printf '%s\n' "$old_versions" | awk 'NF { count++ } END { print count + 0 }')
  if [[ "$old_count" != "1" ]]; then
    if [[ "$old_count" == "0" ]]; then
      reason="no prior version is present in the diff"
    else
      reason="the diff contains ${old_count} possible prior versions"
    fi
    repair_errors+=("${name} ${new_version} in ${lock}: ${reason}")
    continue
  fi

  old_version=$(printf '%s\n' "$old_versions" | awk 'NF { print; exit }')
  repair_locks+=("$lock")
  repair_names+=("$name")
  repair_new_versions+=("$new_version")
  repair_old_versions+=("$old_version")
  repair_manifests+=("$manifest")
done <<< "$candidate_entries"

if ((${#repair_errors[@]} > 0)); then
  echo "FAIL: cannot safely repair ${#repair_errors[@]} cooldown violation(s):"
  for line in "${repair_errors[@]}"; do
    echo "  - ${line}"
  done
  exit 1
fi

rollback_lines=()
repair_pending=()
repair_failures=()
for ((i = 0; i < ${#repair_locks[@]}; i++)); do
  repair_pending+=(true)
  repair_failures+=("")
done
remaining=${#repair_locks[@]}

# The initial update normally primes Cargo's index cache. Standalone fixes fall
# back to the network only when a complete offline pass cannot make progress.
repair_online=false
while ((remaining > 0)); do
  progress=false
  for ((i = 0; i < ${#repair_locks[@]}; i++)); do
    [[ "${repair_pending[$i]}" == true ]] || continue

    lock=${repair_locks[$i]}
    name=${repair_names[$i]}
    new_version=${repair_new_versions[$i]}
    old_version=${repair_old_versions[$i]}
    manifest=${repair_manifests[$i]}

    new_occurrences=$(package_version_occurrences "$lock" "$name" "$new_version")
    if [[ "$new_occurrences" == "0" ]]; then
      old_occurrences=$(package_version_occurrences "$lock" "$name" "$old_version")
      if [[ "$old_occurrences" == "1" ]]; then
        rollback_lines+=("${name} ${new_version} -> ${old_version} (${lock}; resolved by earlier Cargo update)")
        repair_pending[i]=false
        remaining=$((remaining - 1))
        progress=true
        continue
      fi
      echo "FAIL: ${name} ${new_version} disappeared without resolving uniquely to ${old_version} in ${lock}." >&2
      exit 1
    elif [[ "$new_occurrences" != "1" ]]; then
      echo "FAIL: ${name} ${new_version} now has ${new_occurrences} ambiguous package identities in ${lock}." >&2
      exit 1
    fi

    cargo_args=(update)
    if [[ "$repair_online" == false ]]; then
      cargo_args+=(--offline)
    fi
    cargo_args+=(
      --manifest-path "$manifest"
      -p "${name}@${new_version}"
      --precise "$old_version"
    )
    if cargo_output=$(cargo "${cargo_args[@]}" 2>&1); then
      printf '%s\n' "$cargo_output" >&2
      new_occurrences=$(package_version_occurrences "$lock" "$name" "$new_version")
      old_occurrences=$(package_version_occurrences "$lock" "$name" "$old_version")
      if [[ "$new_occurrences" != "0" || "$old_occurrences" != "1" ]]; then
        echo "FAIL: Cargo did not resolve ${name} uniquely from ${new_version} to ${old_version} in ${lock}." >&2
        exit 1
      fi
      rollback_lines+=("${name} ${new_version} -> ${old_version} (${lock})")
      repair_pending[i]=false
      remaining=$((remaining - 1))
      progress=true
    else
      repair_failures[i]=$cargo_output
    fi
  done

  if ((remaining > 0)); then
    if [[ "$progress" == false ]]; then
      if [[ "$repair_online" == false ]]; then
        echo "Offline Cargo rollback made no progress; retrying ${remaining} remaining rollback(s) with network access" >&2
        repair_online=true
        continue
      fi
      echo "FAIL: Cargo could not make progress on ${remaining} cooldown rollback(s):" >&2
      for ((i = 0; i < ${#repair_locks[@]}; i++)); do
        [[ "${repair_pending[$i]}" == true ]] || continue
        echo "  - ${repair_names[$i]} ${repair_new_versions[$i]} -> ${repair_old_versions[$i]} (${repair_locks[$i]})" >&2
        if [[ -n "${repair_failures[$i]}" ]]; then
          printf '%s\n' "${repair_failures[$i]}" >&2
        fi
      done
      exit 1
    elif [[ "$repair_online" == true ]]; then
      repair_online=false
    fi
  fi
done

normalization_lines=()
normalization_count=0
if [[ -n "$SNAPSHOT_DIR" ]]; then
  for lock in "${LOCKS[@]}"; do
    previous_lock="${SNAPSHOT_DIR}/${lock}"
    if cmp -s "$previous_lock" "$lock"; then
      continue
    fi
    current_identities=$(package_identities "$lock")
    previous_identities=$(package_identities "$previous_lock")
    if [[ "$current_identities" == "$previous_identities" ]]; then
      cp -p "$previous_lock" "$lock"
      normalization_lines+=("$lock")
      normalization_count=$((normalization_count + 1))
    fi
  done
fi

validate_lock_manifests

verify_args=(--days "$DAYS" --base "$BASE" --timeout "$TIMEOUT" --db "$DB")
if [[ -f "$AUDITS" ]]; then
  verify_args+=(--audits "$AUDITS")
fi
for lock in "${LOCKS[@]}"; do
  verify_args+=(--lock "$lock")
done
if ! bash "$SCRIPT_PATH" "${verify_args[@]}"; then
  echo "FAIL: cooldown validation still fails after Cargo rollback." >&2
  exit 1
fi

echo
if ((normalization_count > 0)); then
  echo "Restored exact pre-update content for ${normalization_count} lockfile(s):"
  for line in "${normalization_lines[@]}"; do
    echo "  - ${line}"
  done
fi
echo "Rolled back ${#rollback_lines[@]} fresh lockfile update(s):"
for line in "${rollback_lines[@]}"; do
  echo "  - ${line}"
done
echo "Cargo cooldown repair complete"
