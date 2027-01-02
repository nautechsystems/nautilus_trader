#!/usr/bin/env bash
# Validate workspace crates or publish the missing versions to crates.io in one batch.
#
# Usage:
#   publish-cargo-crates.sh [--check|--dry-run]
#
# Required env for publishing:
#   CARGO_REGISTRY_TOKEN - crates.io token, preferably from trusted publishing
#
# Optional env:
#   CARGO_PUBLISH_ATTEMPTS             - cargo publish attempts (default: 3)
#   CARGO_PUBLISH_DELAY_SECONDS        - default delay for polling, retries, and success sleeps
#   CARGO_PUBLISH_POLL_SECONDS         - delay between visibility polls
#   CARGO_PUBLISH_RETRY_DELAY_SECONDS  - retry delay floor after cargo publish failures
#   CARGO_PUBLISH_SUCCESS_DELAY_SECONDS - delay after a successful publish
#   CARGO_PUBLISH_WAIT_TIMEOUT_SECONDS - visibility wait per crate (default: 300)
#   CARGO_REGISTRY_API_URL             - crates.io API base URL (default: https://crates.io/api/v1)
#   CARGO_SPARSE_INDEX_URL             - crates.io sparse index URL (default: https://index.crates.io)
#   CARGO_PUBLISH_USER_AGENT           - crates.io API User-Agent header
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
consumer_check="${script_dir}/check-cargo-publish-consumer.bash"

publish_mode=publish
case "${1:-}" in
  "")
    ;;
  --check)
    publish_mode=check
    shift
    ;;
  --dry-run)
    publish_mode=dry_run
    shift
    ;;
  *)
    echo "Usage: $0 [--check|--dry-run]" >&2
    exit 1
    ;;
esac

if [[ "$#" -ne 0 ]]; then
  echo "Usage: $0 [--check|--dry-run]" >&2
  exit 1
fi

cargo_publish_attempts="${CARGO_PUBLISH_ATTEMPTS:-3}"
cargo_publish_delay_seconds="${CARGO_PUBLISH_DELAY_SECONDS:-30}"
cargo_publish_poll_seconds="${CARGO_PUBLISH_POLL_SECONDS:-$cargo_publish_delay_seconds}"
cargo_publish_retry_delay_seconds="${CARGO_PUBLISH_RETRY_DELAY_SECONDS:-$cargo_publish_delay_seconds}"
cargo_publish_success_delay_seconds="${CARGO_PUBLISH_SUCCESS_DELAY_SECONDS:-$cargo_publish_delay_seconds}"
cargo_publish_wait_timeout_seconds="${CARGO_PUBLISH_WAIT_TIMEOUT_SECONDS:-300}"
cargo_registry_api_url="${CARGO_REGISTRY_API_URL:-https://crates.io/api/v1}"
cargo_sparse_index_url="${CARGO_SPARSE_INDEX_URL:-https://index.crates.io}"
curl_retries="${CURL_RETRIES:-5}"
curl_connect_timeout="${CURL_CONNECT_TIMEOUT:-20}"
curl_max_time="${CURL_MAX_TIME:-300}"

github_url="${GITHUB_SERVER_URL:-https://github.com}"
github_repository="${GITHUB_REPOSITORY:-nautechsystems/nautilus_trader}"
github_run_id="${GITHUB_RUN_ID:-local}"
default_user_agent="nautilus-trader-ci (${github_url}/${github_repository}/actions/runs/${github_run_id})"
cargo_publish_user_agent="${CARGO_PUBLISH_USER_AGENT:-$default_user_agent}"
crates_io_api_requested=false

if [[ "$publish_mode" == publish && -z "${CARGO_REGISTRY_TOKEN:-}" ]]; then
  echo "::error::CARGO_REGISTRY_TOKEN not set."
  exit 1
fi

if ! command -v cargo > /dev/null; then
  echo "::error::cargo not found."
  exit 1
fi
if ! command -v curl > /dev/null; then
  echo "::error::curl not found."
  exit 1
fi
if ! command -v jq > /dev/null; then
  echo "::error::jq not found."
  exit 1
fi

validate_positive_integer() {
  local name=$1
  local value=$2

  if ! [[ "$value" =~ ^[0-9]+$ ]] || [[ "$value" -lt 1 ]]; then
    echo "::error::${name} must be a positive integer."
    exit 1
  fi
}

validate_non_negative_integer() {
  local name=$1
  local value=$2

  if ! [[ "$value" =~ ^[0-9]+$ ]]; then
    echo "::error::${name} must be a non-negative integer."
    exit 1
  fi
}

validate_positive_integer CARGO_PUBLISH_ATTEMPTS "$cargo_publish_attempts"
validate_positive_integer CARGO_PUBLISH_DELAY_SECONDS "$cargo_publish_delay_seconds"
validate_positive_integer CARGO_PUBLISH_POLL_SECONDS "$cargo_publish_poll_seconds"
validate_positive_integer CARGO_PUBLISH_RETRY_DELAY_SECONDS "$cargo_publish_retry_delay_seconds"
validate_positive_integer CARGO_PUBLISH_WAIT_TIMEOUT_SECONDS "$cargo_publish_wait_timeout_seconds"
validate_positive_integer CURL_RETRIES "$curl_retries"
validate_positive_integer CURL_CONNECT_TIMEOUT "$curl_connect_timeout"
validate_positive_integer CURL_MAX_TIME "$curl_max_time"
validate_non_negative_integer CARGO_PUBLISH_SUCCESS_DELAY_SECONDS "$cargo_publish_success_delay_seconds"

work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT

metadata_file="${work_dir}/metadata.json"
publish_plan_file="${work_dir}/publish-plan.tsv"
pending_plan_file="${work_dir}/pending-plan.tsv"
blocked_dependencies_file="${work_dir}/blocked-dependencies.tsv"
blocked_dependency_sources_file="${work_dir}/blocked-dependency-sources.tsv"
response_file="${work_dir}/response.json"
index_response_file="${work_dir}/sparse-index.json"
consumer_seed_lock="${work_dir}/consumer-seed.lock"

cargo metadata --no-deps --format-version=1 > "$metadata_file"

release=false
if [[ "$publish_mode" == publish || "${GITHUB_REF:-}" == refs/heads/master ]]; then
  release=true
fi

jq -r --argjson release "$release" '
  def crates_io_publishable:
    .publish == null or (.publish | index("crates-io"));

  def check_version($version):
    if $release and any($version | split(",")[]; split("+")[0] | endswith("-dev")) then
      error("Cannot release \(.name) \($version). Remove -dev from workspace crate and dependency versions.")
    else . end;

  [.packages[]
    | select(.source == null and crates_io_publishable)
    | check_version(.version)
    | {
        name,
        version,
        deps: ([.dependencies[]
          | select(.path != null)
          | check_version(.req)
          | .name
        ] | unique)
      }
  ] as $packages
  | ($packages | map(.name)) as $names
  | def emit($done):
      if ($done | length) == ($packages | length) then empty
      else
        [ $packages[]
          | select(.name as $name | ($done | index($name) | not))
          | select(((.deps | map(. as $dep | select($names | index($dep)))) - $done | length) == 0)
        ] as $ready
        | if ($ready | length) == 0 then
            [ $packages[]
              | select(.name as $name | ($done | index($name) | not))
              | .name + " waits for "
                + ((.deps | map(. as $dep | select($names | index($dep)) | select($done | index(.) | not)))
                  | join(", "))
            ] as $remaining
            | error("unable to sort publishable crates: " + ($remaining | join("; ")))
          else
            ($ready[] | [.name, .version] | @tsv),
            emit($done + ($ready | map(.name)))
          end
      end;
  emit([])
' "$metadata_file" > "$publish_plan_file"

jq -r '
  def crates_io_publishable:
    .publish == null or (.publish | index("crates-io"));

  [.packages[]
    | select(.source == null)
    | {
        name,
        version,
        publish,
        deps: [.dependencies[]
          | select(.path != null)
          | {name, kind: (.kind // "normal"), optional}
        ]
      }
  ] as $packages
  | ($packages | map({key: .name, value: .}) | from_entries) as $by_name
  | $packages[]
  | select(crates_io_publishable) as $package
  | $package.deps[]?
  | . as $dependency
  | ($by_name[$dependency.name]) as $dependency_package
  | select($dependency_package != null and ($dependency_package | crates_io_publishable | not))
  | [
      $package.name,
      $package.version,
      $dependency.name,
      $dependency_package.version,
      $dependency.kind,
      ($dependency.optional | tostring)
    ]
  | @tsv
' "$metadata_file" > "$blocked_dependencies_file"

jq -r '
  def crates_io_publishable:
    .publish == null or (.publish | index("crates-io"));

  .packages[]
  | select(.source == null and crates_io_publishable) as $package
  | $package.dependencies[]?
  | select(.source != null and (.source | startswith("registry+https://github.com/rust-lang/crates.io-index") | not))
  | [
      $package.name,
      $package.version,
      .name,
      (.kind // "normal"),
      .req,
      .source
    ]
  | @tsv
' "$metadata_file" > "$blocked_dependency_sources_file"

curl_crate_version() {
  local crate_name=$1
  local crate_version=$2

  : > "$response_file"
  curl --proto '=https' --tlsv1.2 --silent --show-error --location \
    --retry "$curl_retries" \
    --retry-all-errors \
    --connect-timeout "$curl_connect_timeout" \
    --max-time "$curl_max_time" \
    --header "User-Agent: ${cargo_publish_user_agent}" \
    --output "$response_file" \
    --write-out '%{http_code}' \
    "${cargo_registry_api_url}/crates/${crate_name}/${crate_version}"
}

sparse_index_path() {
  local crate_name
  local crate_name_length

  crate_name="$(printf '%s' "$1" | LC_ALL=C tr '[:upper:]' '[:lower:]')"
  crate_name_length=${#crate_name}

  case "$crate_name_length" in
    1)
      printf '1/%s' "$crate_name"
      ;;
    2)
      printf '2/%s' "$crate_name"
      ;;
    3)
      printf '3/%s/%s' "${crate_name:0:1}" "$crate_name"
      ;;
    *)
      printf '%s/%s/%s' "${crate_name:0:2}" "${crate_name:2:2}" "$crate_name"
      ;;
  esac
}

curl_sparse_index() {
  local crate_name=$1
  local index_path

  index_path="$(sparse_index_path "$crate_name")"

  : > "$index_response_file"
  curl --proto '=https' --tlsv1.2 --silent --show-error --location \
    --retry "$curl_retries" \
    --retry-all-errors \
    --connect-timeout "$curl_connect_timeout" \
    --max-time "$curl_max_time" \
    --header "User-Agent: ${cargo_publish_user_agent}" \
    --output "$index_response_file" \
    --write-out '%{http_code}' \
    "${cargo_sparse_index_url%/}/${index_path}"
}

version_exists() {
  local crate_name=$1
  local crate_version=$2
  local http_status

  # The crates.io API allows one request per second
  if [[ "$crates_io_api_requested" == true ]]; then
    sleep 1
  fi
  crates_io_api_requested=true
  http_status="$(curl_crate_version "$crate_name" "$crate_version")" || {
    echo "::error::crates.io API transfer failed for ${crate_name} ${crate_version} (curl exit $?)." >&2
    return 2
  }
  case "$http_status" in
    200)
      return 0
      ;;
    404)
      return 1
      ;;
    *)
      echo "::error::crates.io lookup failed for ${crate_name} ${crate_version} (HTTP ${http_status})."
      cat "$response_file"
      echo
      return 2
      ;;
  esac
}

index_version_exists() {
  local crate_name=$1
  local crate_version=$2
  local require_unyanked=${3:-false}
  local http_status

  http_status="$(curl_sparse_index "$crate_name")" || {
    echo "::error::crates.io sparse index transfer failed for ${crate_name} ${crate_version} (curl exit $?)." >&2
    return 2
  }
  case "$http_status" in
    200)
      jq -se --arg version "$crate_version" --argjson require_unyanked "$require_unyanked" \
        'any(.[]; .vers == $version and (($require_unyanked | not) or .yanked == false))' \
        "$index_response_file" > /dev/null
      ;;
    404)
      return 1
      ;;
    *)
      echo "::error::crates.io sparse index lookup failed for ${crate_name} (HTTP ${http_status})."
      cat "$index_response_file"
      echo
      return 2
      ;;
  esac
}

write_consumer_seed_lock() {
  local allowed_versions
  local audit_log="${work_dir}/cooldown-audit.log"
  local audited_versions
  local seed_versions="${work_dir}/consumer-seed.tsv"
  local crate_name
  local crate_version
  local status

  allowed_versions="$(jq -c '.metadata.cooldown.allow // {}' "$metadata_file")"
  if [[ "$allowed_versions" == '{}' ]]; then
    return
  fi

  if ! bash "${script_dir}/../check-cargo-cooldown.sh" --all --lock Cargo.lock > "$audit_log"; then
    cat "$audit_log" >&2
    return 1
  fi

  # Only seed versions the cooldown checker actually audited and reported as fresh
  audited_versions="$(awk '
    /^OK: [0-9]+ audited exception\(s\) inside the / { in_summary = 1; next }
    in_summary && /^  - / { print $2 "\t" $3; next }
    in_summary { exit }
  ' "$audit_log")"
  while IFS=$'\t' read -r crate_name crate_version; do
    if [[ -z "$crate_name" ]]; then
      continue
    fi
    if ! jq -e --arg name "$crate_name" --arg version "$crate_version" \
      '.[$name] == $version' <<< "$allowed_versions" > /dev/null; then
      continue
    fi
    status=0
    index_version_exists "$crate_name" "$crate_version" true || status=$?
    case "$status" in
      0)
        printf '%s\t%s\n' "$crate_name" "$crate_version" >> "$seed_versions"
        ;;
      1) ;;
      *)
        return "$status"
        ;;
    esac
  done <<< "$audited_versions"

  if [[ ! -s "$seed_versions" ]]; then
    return
  fi

  # Cargo preserves these locked releases while applying the cooldown to the rest of the graph
  python3 - "${script_dir}/../../Cargo.lock" "$consumer_seed_lock" "$seed_versions" \
    "$metadata_file" << 'PY'
import json
import sys
import tomllib
from pathlib import Path

workspace_lock, consumer_lock, seed_versions, workspace_metadata = map(Path, sys.argv[1:])
audited = {tuple(line.split("\t")) for line in seed_versions.read_text(encoding="utf-8").splitlines()}
with workspace_lock.open("rb") as file:
    workspace = tomllib.load(file)

metadata = json.loads(workspace_metadata.read_text(encoding="utf-8"))["metadata"]
audit_store = workspace_lock.parent / metadata["vet"]["store"]["path"]
with (audit_store / "audits.toml").open("rb") as file:
    audits = tomllib.load(file).get("audits", {})

seed = []
for package in workspace["package"]:
    name, version = package["name"], package["version"]
    if (
        package.get("source") == "registry+https://github.com/rust-lang/crates.io-index"
        and (name, version) in audited
        and any(
            audit.get("version") == version
            or audit.get("delta", "").partition("->")[2].strip() == version
            for audit in audits.get(name, [])
        )
    ):
        seed.append("\n[[package]]\n")
        for key in ("name", "version", "source", "checksum"):
            seed.append(f"{key} = {json.dumps(package[key])}\n")

if seed:
    header = f'version = {workspace["version"]}\n'
    Path(consumer_lock).write_text(header + "".join(seed), encoding="utf-8")
PY
}

check_dependency_sources() {
  local failed=false
  local package_name
  local package_version
  local dependency_name
  local dependency_kind
  local dependency_req
  local dependency_source

  while IFS=$'\t' read -r package_name package_version dependency_name dependency_kind dependency_req dependency_source; do
    if [[ -z "$package_name" ]]; then
      continue
    fi

    echo "::error::Cannot publish ${package_name} ${package_version}: dependency"
    echo "::error::${dependency_name} ${dependency_req} uses ${dependency_source}."
    echo "::error::kind=${dependency_kind}. Publishable crates must resolve dependencies from crates.io."
    failed=true
  done < "$blocked_dependency_sources_file"

  if [[ "$failed" == true ]]; then
    exit 1
  fi
}

check_blocked_dependencies() {
  local failed=false
  local exists_status=0
  local package_name
  local package_version
  local dependency_name
  local dependency_version
  local dependency_kind
  local optional

  while IFS=$'\t' read -r package_name package_version dependency_name dependency_version dependency_kind optional; do
    if [[ -z "$package_name" ]]; then
      continue
    fi

    set +e
    version_exists "$dependency_name" "$dependency_version"
    exists_status=$?
    set -e

    if [[ "$exists_status" -eq 0 ]]; then
      continue
    fi
    if [[ "$exists_status" -ne 1 ]]; then
      exit "$exists_status"
    fi

    echo "::error::Cannot publish ${package_name} ${package_version}: local dependency"
    echo "::error::${dependency_name} ${dependency_version} is marked publish=false and is absent from crates.io."
    echo "::error::kind=${dependency_kind}, optional=${optional}. Publish the dependency first or mark ${package_name} publish=false."
    failed=true
  done < "$blocked_dependencies_file"

  if [[ "$failed" == true ]]; then
    exit 1
  fi
}

wait_for_version() {
  local crate_name=$1
  local crate_version=$2
  local api_ready=false
  local api_deadline
  local exists_status=0
  local index_deadline=0
  local index_ready=false

  api_deadline=$((SECONDS + cargo_publish_wait_timeout_seconds))

  while true; do
    if [[ "$api_ready" == false ]]; then
      set +e
      version_exists "$crate_name" "$crate_version"
      exists_status=$?
      set -e

      if [[ "$exists_status" -eq 0 ]]; then
        api_ready=true
        index_deadline=$((SECONDS + cargo_publish_wait_timeout_seconds))
      elif [[ "$exists_status" -ne 1 ]]; then
        return "$exists_status"
      fi
    fi

    if [[ "$api_ready" == true && "$index_ready" == false ]]; then
      set +e
      index_version_exists "$crate_name" "$crate_version"
      exists_status=$?
      set -e

      if [[ "$exists_status" -eq 0 ]]; then
        index_ready=true
      elif [[ "$exists_status" -ne 1 ]]; then
        return "$exists_status"
      fi
    fi

    if [[ "$api_ready" == true && "$index_ready" == true ]]; then
      return 0
    fi

    if [[ "$api_ready" == false && "$SECONDS" -ge "$api_deadline" ]]; then
      echo "::error::Timed out waiting for ${crate_name} ${crate_version} in the crates.io API."
      return 1
    fi

    if [[ "$api_ready" == true && "$SECONDS" -ge "$index_deadline" ]]; then
      echo "::error::Timed out waiting for ${crate_name} ${crate_version} in the crates.io sparse index."
      return 1
    fi

    sleep "$cargo_publish_poll_seconds"
  done
}

retry_sleep() {
  local attempt=$1
  local sleep_seconds=$((2 ** attempt))

  if [[ "$sleep_seconds" -lt "$cargo_publish_retry_delay_seconds" ]]; then
    sleep_seconds="$cargo_publish_retry_delay_seconds"
  fi

  sleep "$sleep_seconds"
}

success_sleep() {
  if [[ "$cargo_publish_success_delay_seconds" -gt 0 ]]; then
    sleep "$cargo_publish_success_delay_seconds"
  fi
}

select_pending_packages() {
  local crate_name
  local crate_version
  local exists_status=0
  local remaining_plan_file="${pending_plan_file}.next"

  : > "$remaining_plan_file"
  while IFS=$'\t' read -r crate_name crate_version; do
    exists_status=0
    version_exists "$crate_name" "$crate_version" || exists_status=$?
    if [[ "$exists_status" -eq 1 ]]; then
      exists_status=0
      index_version_exists "$crate_name" "$crate_version" || exists_status=$?
    fi
    case "$exists_status" in
      0)
        wait_for_version "$crate_name" "$crate_version"
        echo "Skipping ${crate_name} ${crate_version}: already published."
        ;;
      1)
        printf '%s\t%s\n' "$crate_name" "$crate_version" >> "$remaining_plan_file"
        ;;
      *)
        return "$exists_status"
        ;;
    esac
  done < "$pending_plan_file"
  mv "$remaining_plan_file" "$pending_plan_file"
}

publish_packages() {
  local crate_name
  local package_args=()

  while IFS=$'\t' read -r crate_name _; do
    package_args+=(--package "$crate_name")
  done < "$pending_plan_file"

  # Cargo packages sibling crates together before they enter the registry's cooldown window
  cargo publish "$@" --locked --no-verify "${package_args[@]}"
}

publish_batch() {
  local crate_name
  local crate_version
  local attempt
  local status=0

  for attempt in $(seq 1 "$cargo_publish_attempts"); do
    select_pending_packages
    if [[ ! -s "$pending_plan_file" ]]; then
      return 0
    fi

    echo "Publishing missing crates (attempt ${attempt}/${cargo_publish_attempts})"
    if publish_packages; then
      while IFS=$'\t' read -r crate_name crate_version; do
        wait_for_version "$crate_name" "$crate_version"
      done < "$pending_plan_file"
      success_sleep
      return 0
    else
      status=$?
    fi

    if [[ "$attempt" -lt "$cargo_publish_attempts" ]]; then
      echo "Cargo publish failed (exit=${status}), checking for partial uploads before retrying."
      retry_sleep "$attempt"
    fi
  done

  select_pending_packages
  if [[ ! -s "$pending_plan_file" ]]; then
    return 0
  fi

  echo "::error::Cargo publish failed after ${cargo_publish_attempts} attempts. Versions still missing:"
  cat "$pending_plan_file"
  return "$status"
}

if [[ ! -s "$publish_plan_file" ]]; then
  echo "::error::No publishable workspace crates found."
  exit 1
fi

check_dependency_sources
check_blocked_dependencies

echo "Publishing crates in dependency order:"
nl -w1 -s'. ' "$publish_plan_file"

if [[ "$publish_mode" != check ]]; then
  cp "$publish_plan_file" "$pending_plan_file"
fi

case "$publish_mode" in
  check)
    echo "Cargo crate publish plan is valid."
    ;;
  dry_run)
    unset CARGO_REGISTRY_TOKEN CARGO_REGISTRIES_CRATES_IO_TOKEN
    select_pending_packages
    if [[ -s "$pending_plan_file" ]]; then
      publish_packages --dry-run
    fi
    write_consumer_seed_lock
    bash "$consumer_check" "$publish_plan_file" "$consumer_seed_lock"
    echo "Finished dry-running Cargo crates."
    ;;
  publish)
    publish_batch
    echo "Finished publishing Cargo crates."
    ;;
esac
