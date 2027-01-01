#!/bin/sh

set -eu

WORK_DIR=""
LOOKUP_TIMEOUT=15

main() {
  check_commands

  WORK_DIR=$(mktemp -d "${TMPDIR:-/tmp}/nautilus-outdated.XXXXXX")
  trap cleanup 0

  cargo_output="$WORK_DIR/cargo.txt"
  candidates="$WORK_DIR/candidates.tsv"
  uv_output="$WORK_DIR/uv.txt"

  # Cargo-edit only lists unchanged requirements at verbosity two.
  CARGO_TERM_COLOR=never cargo upgrade --dry-run --incompatible --pinned allow -vv \
    > "$cargo_output" 2> "$WORK_DIR/cargo.stderr" || {
      status=$?
      cat "$WORK_DIR/cargo.stderr" >&2
      exit "$status"
    }
  awk '!/^warning: ignoring .*source is workspace$/ && !/^ +Checking /' "$WORK_DIR/cargo.stderr" >&2
  run_and_capture "$WORK_DIR/uv.status" "$uv_output" \
    env NO_COLOR=1 uv --directory python tree --frozen --depth 1 --all-groups

  cargo tree --locked --workspace --all-features --target all --depth 1 --prefix depth --no-dedupe > "$WORK_DIR/tree"
  parse_cargo "$WORK_DIR/tree" "$cargo_output" > "$candidates"
  parse_pypi "$uv_output" >> "$candidates"
  print_release_ages "$candidates"
}

check_commands() {
  for required_command in cargo uv curl jq awk mktemp tee cat; do
    command -v "$required_command" > /dev/null || {
      printf 'Required command not on PATH: %s\n' "$required_command" >&2
      exit 2
    }
  done
}

cleanup() {
  if [ -n "${WORK_DIR:-}" ] && [ -d "$WORK_DIR" ]; then
    rm -rf "$WORK_DIR"
  fi
}

run_and_capture() (
  status_file=$1
  output_file=$2
  shift 2

  (
    set +e
    "$@"
    printf '%s\n' "$?" > "$status_file"
  ) 2>&1 | tee "$output_file"

  command_status=$(cat "$status_file")
  [ "$command_status" -eq 0 ] || exit "$command_status"
)

parse_cargo() {
  awk '
    NR == FNR {
      if ($1 ~ /^1/ && $2 ~ /^v[0-9]/) {
        resolved[substr($1, 2)] = substr($2, 2)
      }
      next
    }
    NF >= 5 && $(NF-1) ~ /^[0-9]/ {
      current = resolved[$1]
      latest = $(NF-1)
      sub(/[+].*$/, "", latest)
      version = current
      sub(/[+].*$/, "", version)
      if (current != "" && version != latest && !seen[$1]++) {
        printf "cargo\t%s\t%s\t%s\n", $1, current, ($(NF-3) ~ /^=/ ? "=" : "")
      }
    }
  ' "$1" "$2"
}

parse_pypi() {
  awk '
    NR == FNR {
      n = split($0, fields, /"/)
      for (i = 2; i <= n; i += 2) {
        if (fields[i] ~ /==/) pinned[fields[i]] = 1
      }
      next
    }
    $3 ~ /^v[0-9]/ {
      name = $2
      sub(/\[.*$/, "", name)
      sub(/^v/, "", $3)
      if (!seen[name SUBSEP $3]++) {
        printf "pypi\t%s\t%s\t%s\n", name, $3, ((name "==" $3) in pinned ? "==" : "")
      }
    }
  ' python/pyproject.toml "$1"
}

print_release_ages() (
  candidates=$1
  lookup_failures=0
  color_green=
  color_red=
  color_orange=
  color_reset=

  if [ -t 1 ] && [ -z "${NO_COLOR+x}" ]; then
    color_green=$(printf '\033[0;32m')
    color_red=$(printf '\033[0;31m')
    color_orange=$(printf '\033[38;5;208m')
    color_reset=$(printf '\033[0m')
  fi

  printf '\nDependency release ages:\n'

  cargo_days=$(awk '/^\[workspace.metadata.cooldown\]$/ { policy=1; next }
    /^\[/ { policy=0 } policy && $1 == "days" { print $3; exit }' Cargo.toml)
  python_days=$(awk -F '"' '/^exclude-newer = "[0-9]+ days"$/ { print int($2); exit }' python/pyproject.toml)
  : "${cargo_days:?Missing Cargo cooldown}" "${python_days:?Missing uv cooldown}"
  now=$(jq -nr 'now | floor')
  printf '%-7s %-32s %-24s %-20s %-20s %s\n' \
    "source" "package" "current" "release" "released (UTC)" "age"

  tab=$(printf '\t')
  count=0
  while IFS="$tab" read -r ecosystem name current pin; do
    case "$ecosystem" in
      cargo) days=$cargo_days ;;
      pypi) days=$python_days ;;
    esac
    if ! newer_releases "$ecosystem" "$name" "$current" > "$WORK_DIR/releases"; then
      printf 'Could not look up %s releases for %s\n' "$ecosystem" "$name" >&2
      lookup_failures=$((lookup_failures + 1))
      continue
    fi
    if [ -n "$pin" ]; then
      current="$pin$current (pinned)"
    fi
    while IFS="$tab" read -r version published; do
      count=$((count + 1))
      if age=$(format_age "$published" "$now"); then
        released=${published%%.*}
        released=${released%Z}
        released=${released%+00:00}
        release_date=${released%%T*}
        release_clock=${released#*T}
        released="$release_date $release_clock"
      else
        released="unknown"
        age="unknown"
        lookup_failures=$((lookup_failures + 1))
      fi

      color=
      flag=
      case "$age" in
        future) flag="  ** RECENT" ;;
        *d*)
          age_days=${age%%d*}
          if [ "$age_days" -ge "$days" ]; then
            flag="  ** UPGRADABLE"
            color=$color_green
          else
            flag="  ** RECENT"
            color=$color_orange
            if [ "$age_days" -eq 0 ]; then
              color=$color_red
            fi
          fi
          ;;
      esac
      printf '%-7s %-32s %-24s %-20s %-20s %s%s%s%s\n' \
        "$ecosystem" "$name" "$current" "$version" "$released" "$color" "$age" "$flag" "${color:+$color_reset}"
      ecosystem=
      name=
      current=
    done < "$WORK_DIR/releases"
  done < "$candidates"

  if [ "$lookup_failures" -gt 0 ]; then
    printf '\nWarning: %s release age lookup(s) failed.\n' "$lookup_failures" >&2
  elif [ "$count" -eq 0 ]; then
    printf '  All dependencies up to date\n'
  fi
)

newer_releases() (
  case "$1" in
    cargo) url="https://crates.io/api/v1/crates/$2" ;;
    pypi) url="https://pypi.org/pypi/$2/json" ;;
  esac
  curl -fsSL --max-time "$LOOKUP_TIMEOUT" -A "nautilus-outdated/1.0" \
    "$url" -o "$WORK_DIR/registry.json" || return 1
  jq -r --arg source "$1" --arg current "$3" '
    def version_key:
      if $source == "cargo" then
        capture("^(?<release>[0-9]+([.][0-9]+)*)([+][0-9A-Za-z.-]+)?$")
      else
        capture("^(?:(?<epoch>[0-9]+)!)?(?<release>[0-9]+([.][0-9]+)*)(?:[.]post(?<post>[0-9]+))?$")
      end
      | [(.epoch // "0" | tonumber),
         (.release | sub("([.]0)+$"; "") | split(".") | map(tonumber)),
         (.post // "-1" | tonumber)];
    ($current | version_key) as $pin
    | if $source == "cargo" then
        [.versions[] | select(.yanked | not) | [.num, .created_at]]
      else
        [.releases | to_entries[]
          | [.value[] | select(.yanked | not) | .upload_time_iso_8601] as $times
          | select($times | length > 0) | [.key, ($times | min)]]
      end
    | map(.[0] as $version | ($version | version_key) as $key
          | select($key > $pin) | [$key, .])
    | sort_by(.[0]) | reverse[] | .[1] | @tsv
  ' "$WORK_DIR/registry.json"
)

format_age() (
  published=$1
  now=$2

  published_seconds=$(jq -ner --arg timestamp "$published" '
    $timestamp
    | sub("\\+00:00$"; "Z")
    | sub("\\.[0-9]+Z$"; "Z")
    | fromdateiso8601
    | floor
  ' 2> /dev/null) || return 1
  age_seconds=$((now - published_seconds))

  if [ "$age_seconds" -lt 0 ]; then
    printf 'future'
    return
  fi

  days=$((age_seconds / 86400))
  hours=$(((age_seconds % 86400) / 3600))
  printf '%3dd %2dh' "$days" "$hours"
)

main "$@"
