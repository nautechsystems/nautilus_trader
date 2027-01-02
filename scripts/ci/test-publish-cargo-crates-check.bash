#!/usr/bin/env bash
# Test Cargo publish planning with mocked cargo metadata and crates.io lookups.
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "${script_dir}/../.." && pwd)"
work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT

fail() {
  echo "::error::$1" >&2
  exit 1
}

write_mock_commands() {
  local mock_bin=$1

  mkdir -p "$mock_bin"

  cat > "${mock_bin}/cargo" << 'MOCK'
#!/usr/bin/env bash
set -euo pipefail

write_mock_package() {
  local crate_name=$1
  local crate_version=$2
  local package_dir="${CARGO_TARGET_DIR:?}/package"
  local source_dir="${package_dir}/${crate_name}-${crate_version}"

  mkdir -p "${source_dir}/src"
  cat > "${source_dir}/Cargo.toml" << TOML
[package]
name = "${crate_name}"
version = "${crate_version}"
edition = "2024"

[features]
defi = []
high-precision = []
hypersync = []
turmoil = []

[lib]
path = "src/lib.rs"
TOML
  printf '\n' > "${source_dir}/src/lib.rs"
  tar -czf "${package_dir}/${crate_name}-${crate_version}.crate" \
    -C "$package_dir" "${crate_name}-${crate_version}"
}

if [[ "$*" == "metadata --no-deps --format-version=1" ]]; then
  cat "${MOCK_CARGO_METADATA:?}"
  exit 0
fi

if [[ "${1:-}" == "metadata" && "$*" == "metadata --format-version=1 --manifest-path "* ]]; then
  if [[ -n "${MOCK_COOLDOWN_LOG:-}" ]]; then
    printf 'metadata\n' >> "$MOCK_COOLDOWN_LOG"
  fi
  if [[ -n "${CARGO_REGISTRY_TOKEN:-}" || -n "${CARGO_REGISTRIES_CRATES_IO_TOKEN:-}" ]]; then
    echo "consumer metadata inherited a crates.io token" >&2
    exit 2
  fi

  if [[ "$*" != *" --features blockchain" ]]; then
    if ! grep -Fxq 'exclude = ["packages"]' "$4"; then
      echo "consumer workspace must exclude the extracted packages" >&2
      exit 2
    fi
    consumer_lock="${4%/*}/Cargo.lock"
    if [[ -n "${MOCK_EXPECT_CONSUMER_LOCK:-}" ]]; then
      diff -u "$MOCK_EXPECT_CONSUMER_LOCK" "$consumer_lock"
    elif [[ -e "$consumer_lock" ]]; then
      echo "consumer should resolve from scratch without cooldown exceptions" >&2
      exit 2
    fi

    model_features='["high-precision"]'
    adapter_package='[]'
    case "${MOCK_CARGO_CONSUMER_GRAPH:-valid}" in
      cli-standard-precision) model_features='[]' ;;
      cli-defi) model_features='["high-precision", "defi"]' ;;
      cli-blockchain) adapter_package='[{"name":"nautilus-blockchain","id":"blockchain"}]' ;;
    esac
    jq -n --argjson features "$model_features" --argjson adapter "$adapter_package" '
      {
        packages: ([{name: "nautilus-model", id: "model"}] + $adapter),
        resolve: {nodes: [{id: "model", features: $features}]}
      }
    '
    exit 0
  fi

  registry_source='"registry+https://github.com/rust-lang/crates.io-index"'
  arrow_source=$registry_source
  extra_package=""
  case "${MOCK_CARGO_CONSUMER_GRAPH:-valid}" in
    local-arrow)
      arrow_source=null
      ;;
    duplicate-arrow | duplicate-parquet)
      duplicate_name=${MOCK_CARGO_CONSUMER_GRAPH#duplicate-}
      extra_package=',
    {"name":"'"${duplicate_name}"'","version":"99.2.0","source":'"${registry_source}"'}'
      ;;
    thrift)
      extra_package=',
    {"name":"thrift","version":"0.17.0","source":'"${registry_source}"'}'
      ;;
  esac

  jq --arg graph "${MOCK_CARGO_CONSUMER_GRAPH:-valid}" \
    '.packages |= map(select(("missing-" + .name) != $graph))' << JSON
{
  "packages": [
    {"name":"arrow","version":"100.1.0","source":${arrow_source}},
    {"name":"parquet","version":"100.1.0","source":${registry_source}}${extra_package}
  ]
}
JSON
  exit 0
fi

if [[ "${1:-}" == "check" && "$*" == "check --locked --manifest-path "* ]]; then
  if [[ -n "${MOCK_COOLDOWN_LOG:-}" ]]; then
    printf 'check\n' >> "$MOCK_COOLDOWN_LOG"
  fi
  exit 0
fi

if [[ "$*" == "package --locked --no-verify --package "* ]]; then
  if [[ -n "${MOCK_COOLDOWN_LOG:-}" ]]; then
    printf 'package\n' >> "$MOCK_COOLDOWN_LOG"
  fi
  if [[ -n "${CARGO_REGISTRY_TOKEN:-}" || -n "${CARGO_REGISTRIES_CRATES_IO_TOKEN:-}" ]]; then
    echo "cargo package inherited a crates.io token" >&2
    exit 2
  fi

  if [[ -n "${MOCK_CARGO_LOG:-}" ]]; then
    printf '%s\n' "$*" >> "$MOCK_CARGO_LOG"
  fi
  shift 3
  while [[ $# -gt 0 ]]; do
    if [[ "$1" != --package || $# -lt 2 ]]; then
      echo "unexpected cargo package args: $*" >&2
      exit 2
    fi
    package_version="$(jq -er --arg name "$2" \
      '.packages[] | select(.name == $name) | .version' "${MOCK_CARGO_METADATA:?}")"
    write_mock_package "$2" "$package_version"
    shift 2
  done
  exit 0
fi

if [[ "${1:-}" == "publish" ]]; then
  command_line="$*"
  cargo_log=${MOCK_CARGO_LOG:-}
  crate_names=()
  dry_run=false

  if [[ -n "$cargo_log" ]]; then
    printf '%s\n' "$command_line" >> "$cargo_log"
  fi

  case "$command_line" in
    "publish --dry-run --locked --no-verify --package "*)
      dry_run=true
      ;;
    "publish --locked --no-verify --package "*)
      ;;
    *)
      echo "unexpected cargo args: $command_line" >&2
      exit 2
      ;;
  esac

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --package)
        crate_names+=("$2")
        shift 2
        ;;
      *)
        shift
        ;;
    esac
  done

  if [[ "${#crate_names[@]}" -eq 0 ]]; then
    echo "cargo publish mock missing --package" >&2
    exit 2
  fi

  if [[ "$dry_run" == true ]]; then
    if [[ -n "${CARGO_REGISTRY_TOKEN:-}" || -n "${CARGO_REGISTRIES_CRATES_IO_TOKEN:-}" ]]; then
      echo "cargo publish dry run inherited a crates.io token" >&2
      exit 2
    fi
    exit 0
  fi

  case "${MOCK_REGISTRY_LAG:-}" in
    api) lagging_url=https://crates.io/api/v1/crates/mock-dev/1.0.0 ;;
    index) lagging_url=https://index.crates.io/mo/ck/mock-dev ;;
    *) lagging_url="" ;;
  esac
  if [[ -n "$lagging_url" ]] && [[ "$(grep -Fxc -- "$lagging_url" "${MOCK_CURL_LOG:?}")" -lt 2 ]]; then
    echo "cargo publish started while the registry still served stale data" >&2
    exit 2
  fi

  for crate_name in "${crate_names[@]}"; do
    crate_version="$(
      jq -r --arg name "$crate_name" \
        '.packages[] | select(.name == $name) | .version' \
        "${MOCK_CARGO_METADATA:?}"
    )"
    if grep -Fxq "${crate_name} ${crate_version}" "${MOCK_CRATES_IO_EXISTS_FILE:?}"; then
      echo "cargo publish tried to upload ${crate_name} ${crate_version} again" >&2
      exit 2
    fi
    printf '%s %s\n' "$crate_name" "$crate_version" >> "${MOCK_CRATES_IO_EXISTS_FILE:?}"
    if [[ "$crate_name" == "${MOCK_PUBLISH_FAIL_AFTER:-}" ]]; then
      exit 101
    fi
  done

  exit 0
fi

echo "unexpected cargo args: $*" >&2
exit 2
MOCK

  cat > "${mock_bin}/curl" << 'MOCK'
#!/usr/bin/env bash
set -euo pipefail

output=""
url=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --output)
      output=$2
      shift 2
      ;;
    --proto | --retry | --connect-timeout | --max-time | --header | --write-out)
      shift 2
      ;;
    --tlsv1.2 | --silent | --show-error | --location | --retry-all-errors)
      shift
      ;;
    *)
      url=$1
      shift
      ;;
  esac
done

if [[ -z "$output" || -z "$url" ]]; then
  echo "curl mock missing output or URL" >&2
  exit 2
fi

first_request=false
if ! grep -Fxq -- "$url" "${MOCK_CURL_LOG:?}" 2>/dev/null; then
  first_request=true
fi
printf '%s\n' "$url" >> "$MOCK_CURL_LOG"

if [[ "${MOCK_REGISTRY_LAG:-}" == retry ]]; then
  case "$url" in
    https://crates.io/api/v1/crates/mock-dev/1.0.0 | https://index.crates.io/mo/ck/mock-dev)
      if grep -Fxq 'mock-build 1.0.0' "${MOCK_CRATES_IO_EXISTS_FILE:?}"; then
        : > "$output"
        printf '404'
        exit 0
      fi
      ;;
  esac
fi

case "$url" in
  https://crates.io/api/v1/crates/*/*)
    crate_spec=${url#https://crates.io/api/v1/crates/}
    crate_name=${crate_spec%/*}
    crate_version=${crate_spec##*/}
    if [[ "${MOCK_TRANSFER_FAILURE:-}" == api && "$crate_name" == mock-dev ]]; then
      printf '{"errors":[' > "$output"
      printf '404'
      exit 18
    fi
    error_status="$(
      awk -v name="$crate_name" -v version="$crate_version" \
        '$1 == name && $2 == version { print $3; exit }' \
        "${MOCK_CRATES_IO_ERROR_FILE:?}"
    )"
    if [[ -n "$error_status" ]]; then
      printf '{"errors":[{"detail":"mock registry failure"}]}\n' > "$output"
      printf '%s' "$error_status"
      exit 0
    fi
    if [[ "${MOCK_REGISTRY_LAG:-}" == api && "$crate_name" == mock-dev && "$first_request" == true ]]; then
      printf '{"errors":[{"detail":"Not Found"}]}\n' > "$output"
      printf '404'
      exit 0
    fi
    if grep -Fxq "${crate_name} ${crate_version}" "${MOCK_CRATES_IO_EXISTS_FILE:?}"; then
      printf '{"version":{}}\n' > "$output"
      printf '200'
    else
      printf '{"errors":[{"detail":"Not Found"}]}\n' > "$output"
      printf '404'
    fi
    ;;
  https://index.crates.io/*)
    crate_name=${url##*/}
    if [[ "$crate_name" == mock-approved ]]; then
      printf '{"vers":"1.2.3","yanked":%s}\n' "${MOCK_COOLDOWN_YANKED:-false}" > "$output"
      printf '200'
      exit 0
    fi
    if [[ "${MOCK_TRANSFER_FAILURE:-}" == index && "$crate_name" == mock-dev ]]; then
      printf '{"vers":"0.9.0"}\n' > "$output"
      printf '200'
      exit 18
    fi
    if [[ "${MOCK_REGISTRY_LAG:-}" == index && "$crate_name" == mock-dev && "$first_request" == true ]]; then
      printf '{"vers":"0.9.0"}\n' > "$output"
      printf '200'
      exit 0
    fi
    if awk -v name="$crate_name" '$1 == name { found = 1 } END { exit !found }' \
      "${MOCK_CRATES_IO_EXISTS_FILE:?}"; then
      awk -v name="$crate_name" \
        '$1 == name { printf "{\"vers\":\"%s\",\"yanked\":false}\n", $2 }' \
        "${MOCK_CRATES_IO_EXISTS_FILE:?}" > "$output"
      printf '200'
    else
      : > "$output"
      printf '404'
    fi
    ;;
  *)
    echo "unexpected curl URL: $url" >&2
    exit 2
    ;;
esac
MOCK

  cat > "${mock_bin}/sleep" << 'MOCK'
#!/usr/bin/env bash
set -euo pipefail

if [[ "$*" == 1 ]]; then
  printf 'sleep 1\n' >> "${MOCK_CURL_LOG:?}"
  exit 0
fi

if [[ "$*" == "${MOCK_EXPECTED_SLEEP:-}" ]]; then
  exit 0
fi

echo "unexpected sleep: $*" >&2
exit 2
MOCK

  chmod +x "${mock_bin}/cargo" "${mock_bin}/curl" "${mock_bin}/sleep"
}

write_dev_build_metadata() {
  local metadata_file=$1

  cat > "$metadata_file" << 'JSON'
{
  "packages": [
    {
      "name": "mock-root",
      "version": "1.0.0",
      "source": null,
      "publish": null,
      "dependencies": [
        {
          "name": "mock-dev",
          "req": "^1.0.0",
          "kind": "dev",
          "optional": false,
          "path": "crates/mock-dev",
          "source": null
        },
        {
          "name": "mock-build",
          "req": "^1.0.0",
          "kind": "build",
          "optional": false,
          "path": "crates/mock-build",
          "source": null
        },
        {
          "name": "serde",
          "req": "^1",
          "kind": null,
          "optional": false,
          "path": null,
          "source": "registry+https://github.com/rust-lang/crates.io-index"
        }
      ]
    },
    {
      "name": "mock-dev",
      "version": "1.0.0",
      "source": null,
      "publish": null,
      "dependencies": []
    },
    {
      "name": "mock-build",
      "version": "1.0.0",
      "source": null,
      "publish": null,
      "dependencies": []
    },
    {
      "name": "nautilus-blockchain",
      "version": "0.63.0",
      "source": null,
      "publish": null,
      "dependencies": []
    },
    {
      "name": "nautilus-cli",
      "version": "0.63.0",
      "source": null,
      "publish": null,
      "dependencies": []
    },
    {
      "name": "mock-private",
      "version": "1.0.0",
      "source": null,
      "publish": [],
      "dependencies": []
    }
  ]
}
JSON
}

write_git_only_metadata() {
  local metadata_file=$1

  cat > "$metadata_file" << 'JSON'
{
  "packages": [
    {
      "name": "mock-git-parent",
      "version": "1.0.0",
      "source": null,
      "publish": null,
      "dependencies": [
        {
          "name": "ecgfp5",
          "req": "*",
          "kind": "dev",
          "optional": false,
          "path": null,
          "source": "git+https://github.com/example/ecgfp5?rev=abc123#abc123"
        }
      ]
    }
  ]
}
JSON
}

write_cycle_metadata() {
  local metadata_file=$1

  cat > "$metadata_file" << 'JSON'
{
  "packages": [
    {
      "name": "mock-cycle-a",
      "version": "1.0.0",
      "source": null,
      "publish": null,
      "dependencies": [
        {
          "name": "mock-cycle-b",
          "req": "^1.0.0",
          "kind": "dev",
          "optional": false,
          "path": "crates/mock-cycle-b",
          "source": null
        }
      ]
    },
    {
      "name": "mock-cycle-b",
      "version": "1.0.0",
      "source": null,
      "publish": null,
      "dependencies": [
        {
          "name": "mock-cycle-a",
          "req": "^1.0.0",
          "kind": "build",
          "optional": false,
          "path": "crates/mock-cycle-a",
          "source": null
        }
      ]
    }
  ]
}
JSON
}

write_empty_plan_metadata() {
  local metadata_file=$1

  cat > "$metadata_file" << 'JSON'
{
  "packages": [
    {
      "name": "mock-private-only",
      "version": "1.0.0",
      "source": null,
      "publish": [],
      "dependencies": []
    }
  ]
}
JSON
}

write_crates_io_dependency_metadata() {
  local metadata_file=$1

  cat > "$metadata_file" << 'JSON'
{
  "packages": [
    {
      "name": "mock-public",
      "version": "1.0.0",
      "source": null,
      "publish": null,
      "dependencies": [
        {
          "name": "mock-existing-private",
          "req": "^0.3.0",
          "kind": null,
          "optional": false,
          "path": "crates/mock-existing-private",
          "source": null
        }
      ]
    },
    {
      "name": "mock-existing-private",
      "version": "0.3.0",
      "source": null,
      "publish": [],
      "dependencies": []
    }
  ]
}
JSON
}

run_publish_script() {
  local mode=$1
  local metadata_file=$2
  local exists_file=$3
  local curl_log=$4
  local cargo_log=${5:-}
  local cargo_registry_token=${6:-}

  (
    cd "$repo_root"
    if [[ -n "$mode" ]]; then
      env \
        PATH="${mock_bin}:${PATH}" \
        CARGO_PUBLISH_SUCCESS_DELAY_SECONDS=0 \
        CARGO_REGISTRY_TOKEN="$cargo_registry_token" \
        CARGO_REGISTRIES_CRATES_IO_TOKEN="$cargo_registry_token" \
        MOCK_CARGO_LOG="$cargo_log" \
        MOCK_CARGO_METADATA="$metadata_file" \
        MOCK_CRATES_IO_ERROR_FILE="$error_file" \
        MOCK_CRATES_IO_EXISTS_FILE="$exists_file" \
        MOCK_CURL_LOG="$curl_log" \
        CURL_CONNECT_TIMEOUT=1 \
        CURL_MAX_TIME=1 \
        CURL_RETRIES=1 \
        bash "${script_dir}/publish-cargo-crates.sh" "$mode"
    else
      env \
        PATH="${mock_bin}:${PATH}" \
        CARGO_PUBLISH_SUCCESS_DELAY_SECONDS=0 \
        CARGO_REGISTRY_TOKEN="$cargo_registry_token" \
        CARGO_REGISTRIES_CRATES_IO_TOKEN="$cargo_registry_token" \
        MOCK_CARGO_LOG="$cargo_log" \
        MOCK_CARGO_METADATA="$metadata_file" \
        MOCK_CRATES_IO_ERROR_FILE="$error_file" \
        MOCK_CRATES_IO_EXISTS_FILE="$exists_file" \
        MOCK_CURL_LOG="$curl_log" \
        CURL_CONNECT_TIMEOUT=1 \
        CURL_MAX_TIME=1 \
        CURL_RETRIES=1 \
        bash "${script_dir}/publish-cargo-crates.sh"
    fi
  )
}

run_publish_check() {
  local metadata_file=$1
  local exists_file=$2
  local curl_log=$3
  local cargo_log=${4:-}

  run_publish_script "--check" "$metadata_file" "$exists_file" "$curl_log" "$cargo_log"
}

assert_contains() {
  local file=$1
  local pattern=$2
  local message=$3

  if ! grep -Fq -- "$pattern" "$file"; then
    echo "expected pattern: $pattern" >&2
    echo "actual output:" >&2
    cat "$file" >&2
    fail "$message"
  fi
}

assert_not_contains() {
  local file=$1
  local pattern=$2
  local message=$3

  if grep -Fq -- "$pattern" "$file"; then
    echo "unexpected pattern: $pattern" >&2
    echo "actual output:" >&2
    cat "$file" >&2
    fail "$message"
  fi
}

mock_bin="${work_dir}/mock-bin"
write_mock_commands "$mock_bin"

exists_file="${work_dir}/existing-crates.txt"
: > "$exists_file"
error_file="${work_dir}/crates-io-errors.txt"
: > "$error_file"

dev_build_metadata="${work_dir}/dev-build-metadata.json"
write_dev_build_metadata "$dev_build_metadata"
dev_build_output="${work_dir}/dev-build-output.txt"
dev_build_curl_log="${work_dir}/dev-build-curl.log"
dev_build_cargo_log="${work_dir}/dev-build-cargo.log"
: > "$dev_build_curl_log"
: > "$dev_build_cargo_log"
run_publish_check "$dev_build_metadata" "$exists_file" "$dev_build_curl_log" "$dev_build_cargo_log" \
  > "$dev_build_output" 2>&1

assert_contains "$dev_build_output" $'1. mock-dev\t1.0.0' \
  "dev path dependency was not published before its dependent crate."
assert_contains "$dev_build_output" $'2. mock-build\t1.0.0' \
  "build path dependency was not published before its dependent crate."
assert_contains "$dev_build_output" $'5. mock-root\t1.0.0' \
  "dependent crate was not published after its dev and build path dependencies."
assert_contains "$dev_build_output" "Cargo crate publish plan is valid." \
  "dev/build dependency publish plan should pass."

if [[ -s "$dev_build_curl_log" ]]; then
  cat "$dev_build_curl_log" >&2
  fail "dev/build publishable graph should not query crates.io versions."
fi

if [[ -s "$dev_build_cargo_log" ]]; then
  cat "$dev_build_cargo_log" >&2
  fail "--check mode should not run cargo publish."
fi

dev_version_output="${work_dir}/dev-version-output.txt"

assert_release_rejected() {
  local metadata=$1
  local expected=$2
  local mode=${3:-}

  if run_publish_script "$mode" "$metadata" \
    "$exists_file" "$dev_build_curl_log" "$dev_build_cargo_log" "mock-token" \
    > "$dev_version_output" 2>&1; then
    fail "${mode:-publish} accepted $expected for release."
  fi
  assert_contains "$dev_version_output" "Cannot release $expected" \
    "release should identify the development version."
}

for version in "1.0.0-dev" "1.0.0-dev+ci.1"; do
  dev_version_metadata="${work_dir}/${version}.json"
  jq --arg version "$version" '(.packages[] | select(.name == "mock-root").version) = $version' \
    "$dev_build_metadata" > "$dev_version_metadata"
  GITHUB_REF=refs/heads/nightly run_publish_check "$dev_version_metadata" "$exists_file" \
    "$dev_build_curl_log" "$dev_build_cargo_log" > "$dev_version_output" 2>&1
  GITHUB_REF=refs/heads/master assert_release_rejected "$dev_version_metadata" "mock-root $version" --check
  GITHUB_REF="" assert_release_rejected "$dev_version_metadata" "mock-root $version"
done
dev_requirement_metadata="${work_dir}/dev-requirement-metadata.json"
for req in "^1.0.0-dev" ">=1.0.0-dev, <1.1.0"; do
  jq --arg req "$req" '(.packages[].dependencies[] | select(.name == "mock-build").req) = $req' \
    "$dev_build_metadata" > "$dev_requirement_metadata"
  GITHUB_REF=refs/heads/master assert_release_rejected "$dev_requirement_metadata" "mock-build $req" --check
done
if [[ -s "$dev_build_curl_log" || -s "$dev_build_cargo_log" ]]; then
  fail "development versions must stop release before registry access or publication."
fi

dry_run_exists_file="${work_dir}/dry-run-existing-crates.txt"
dry_run_output="${work_dir}/dry-run-output.txt"
dry_run_curl_log="${work_dir}/dry-run-curl.log"
dry_run_cargo_log="${work_dir}/dry-run-cargo.log"
dry_run_expected_cargo_log="${work_dir}/dry-run-expected-cargo.log"
printf '%s\n' 'nautilus-cli 0.63.0' > "$dry_run_exists_file"
: > "$dry_run_curl_log"
: > "$dry_run_cargo_log"
GITHUB_REF=refs/heads/nightly run_publish_script "--dry-run" "${work_dir}/1.0.0-dev.json" "$dry_run_exists_file" \
  "$dry_run_curl_log" "$dry_run_cargo_log" "mock-token" \
  > "$dry_run_output" 2>&1

cat > "$dry_run_expected_cargo_log" << 'EXPECTED'
publish --dry-run --locked --no-verify --package mock-dev --package mock-build --package nautilus-blockchain --package mock-root
package --locked --no-verify --package mock-dev --package mock-build --package nautilus-blockchain --package nautilus-cli --package mock-root
EXPECTED

if ! cmp -s "$dry_run_expected_cargo_log" "$dry_run_cargo_log"; then
  echo "expected cargo commands:" >&2
  cat "$dry_run_expected_cargo_log" >&2
  echo "actual cargo commands:" >&2
  cat "$dry_run_cargo_log" >&2
  fail "--dry-run mode did not rehearse the same Cargo publish batch and check its consumers."
fi
assert_contains "$dry_run_output" "Finished dry-running Cargo crates." \
  "--dry-run mode did not finish successfully."
assert_contains "$dry_run_output" "Cargo published consumer graph is valid" \
  "--dry-run mode did not validate the published consumer graph."
assert_not_contains "$dry_run_output" "CARGO_REGISTRY_TOKEN not set." \
  "--dry-run mode should not require CARGO_REGISTRY_TOKEN."

assert_contains "$dry_run_curl_log" "https://crates.io/api/v1/crates/mock-root/1.0.0-dev" \
  "--dry-run mode must select pending packages using the registry."

(
  source_script_dir=$script_dir
  repo_root="${work_dir}/cooldown-repo"
  script_dir="${repo_root}/scripts/ci"
  mkdir -p "$script_dir" "${repo_root}/.supply-chain"
  cp "${source_script_dir}/publish-cargo-crates.sh" \
    "${source_script_dir}/check-cargo-publish-consumer.bash" "$script_dir"

  cat > "${repo_root}/scripts/check-cargo-cooldown.sh" << 'MOCK'
#!/usr/bin/env bash
set -euo pipefail
[[ "$*" == "--all --lock Cargo.lock" ]]
printf 'audit\n' >> "${MOCK_COOLDOWN_LOG:?}"
if [[ "${MOCK_COOLDOWN_REJECT:-false}" == true ]]; then
  echo "Cooldown audit rejected the workspace lock"
  exit 1
fi
echo "OK: 3 audited exception(s) inside the 3-day cooldown:"
echo "  - mock-approved 1.2.3"
echo "  - mock-unlisted 5.0.0"
echo "  - mock-misaudited 7.0.0"
MOCK

  expected_lock="${work_dir}/expected-consumer.lock"
  cat > "$expected_lock" << 'LOCK'
version = 4

[[package]]
name = "mock-approved"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "22ac3c20c7a2e1ac97c5c37300bc71652de9a74b73c1c0208ac83c518f06a610"
LOCK
  cat "$expected_lock" > "${repo_root}/Cargo.lock"
  cat >> "${repo_root}/Cargo.lock" << 'LOCK'
dependencies = ["mock-unapproved"]

[[package]]
name = "mock-approved"
version = "2.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "25e598864cea966a1a0135b4ea19fde1ece8319a85484ca4826831aa91cc7fe01"

[[package]]
name="mock-unapproved"
version = "3.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "488be01cea48fdc239e26a1c432678cf31d7ea735cde00bd0c8b71d8bfbf356f9"

[[package]]
name = "mock-local"
version = "4.0.0"

[[package]]
name = "mock-unlisted"
version = "5.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "f1e23f19fa7c91f71e719406e59be31cfc48dff12401d558f31eec1553f869ed"

[[package]]
name = "mock-misaudited"
version = "7.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "b00cc6160bb64d94a359a17e7f560821a60119ffa4353f92e0bbae63c26511043"
LOCK
  cat > "${repo_root}/.supply-chain/audits.toml" << 'AUDITS'
[[audits.mock-approved]]
delta = "1.2.0 -> 1.2.3"

[[audits.mock-unapproved]]
version = "3.0.0"

[[audits.mock-unlisted]]
version = "5.0.0"

[[audits.mock-misaudited]]
delta = "6.0.0 -> 6.1.0" # "6.0.0 -> 7.0.0"
AUDITS
  cooldown_metadata="${work_dir}/cooldown-metadata.json"
  jq '.metadata.vet.store.path = ".supply-chain" | .metadata.cooldown.allow = {
    "mock-approved": "1.2.3", "mock-unapproved": "3.0.0", "mock-local": "4.0.0",
    "mock-unlisted": "6.0.0", "mock-misaudited": "7.0.0"
  }' \
    "$dev_build_metadata" > "$cooldown_metadata"
  cooldown_exists_file="${work_dir}/cooldown-existing-crates.txt"
  printf '%s\n' 'mock-unapproved 3.0.0' 'mock-unlisted 5.0.0' 'mock-misaudited 7.0.0' > "$cooldown_exists_file"

  cooldown_output="${work_dir}/cooldown-output.txt"
  export MOCK_COOLDOWN_LOG="${work_dir}/cooldown-calls.log"
  MOCK_EXPECT_CONSUMER_LOCK="$expected_lock" run_publish_script --dry-run \
    "$cooldown_metadata" "$cooldown_exists_file" "$dry_run_curl_log" \
    > "$cooldown_output" 2>&1
  if [[ "$(cat "$MOCK_COOLDOWN_LOG")" != $'audit\npackage\nmetadata\nmetadata\ncheck' ]]; then
    fail "consumer cooldown exceptions must pass the audit before resolution."
  fi
  assert_contains "$cooldown_output" "Cargo published consumer graph is valid" \
    "consumer should resolve with exactly the approved registry release."

  : > "$MOCK_COOLDOWN_LOG"
  if MOCK_COOLDOWN_REJECT=true \
    run_publish_script --dry-run "$cooldown_metadata" "$cooldown_exists_file" "$dry_run_curl_log" \
    > "$cooldown_output" 2>&1; then
    fail "consumer should fail when the cooldown audit rejects the workspace lock."
  fi
  assert_contains "$cooldown_output" "Cooldown audit rejected the workspace lock" \
    "consumer must report a rejected cooldown audit."
  if [[ "$(cat "$MOCK_COOLDOWN_LOG")" != audit ]]; then
    fail "consumer must stop before resolution when the audit fails."
  fi

  MOCK_COOLDOWN_YANKED=true run_publish_script --dry-run \
    "$cooldown_metadata" "$cooldown_exists_file" "$dry_run_curl_log" \
    > "$cooldown_output" 2>&1
  assert_contains "$cooldown_output" "Cargo published consumer graph is valid" \
    "consumer must resolve without a seed lockfile when the audited exception is yanked."
)

for graph in local-arrow duplicate-arrow duplicate-parquet missing-arrow missing-parquet thrift \
  cli-standard-precision cli-defi cli-blockchain; do
  graph_output="${work_dir}/${graph}-output.txt"
  if MOCK_CARGO_CONSUMER_GRAPH="$graph" \
    run_publish_script "--dry-run" "$dev_build_metadata" "$dry_run_exists_file" \
    "$dry_run_curl_log" "$dry_run_cargo_log" \
    > "$graph_output" 2>&1; then
    fail "--dry-run mode should reject the ${graph} consumer graph."
  fi

  case "$graph" in
    thrift) expected_error="Published consumer graph resolved thrift" ;;
    cli-*) expected_error="Expected the standalone CLI to enable model high precision" ;;
    *) expected_error="Expected exactly one crates.io release of ${graph#*-}" ;;
  esac
  assert_contains "$graph_output" "$expected_error" \
    "--dry-run mode did not report why it rejected the ${graph} consumer graph."
done

publish_no_token_exists_file="${work_dir}/publish-no-token-existing-crates.txt"
publish_no_token_output="${work_dir}/publish-no-token-output.txt"
publish_no_token_curl_log="${work_dir}/publish-no-token-curl.log"
publish_no_token_cargo_log="${work_dir}/publish-no-token-cargo.log"
: > "$publish_no_token_exists_file"
: > "$publish_no_token_curl_log"
: > "$publish_no_token_cargo_log"
set +e
run_publish_script "" "$dev_build_metadata" "$publish_no_token_exists_file" \
  "$publish_no_token_curl_log" "$publish_no_token_cargo_log" \
  > "$publish_no_token_output" 2>&1
publish_no_token_status=$?
set -e

if [[ "$publish_no_token_status" -eq 0 ]]; then
  fail "publish mode without CARGO_REGISTRY_TOKEN should fail."
fi
assert_contains "$publish_no_token_output" "CARGO_REGISTRY_TOKEN not set." \
  "publish mode without a token did not report the missing token."

if [[ -s "$publish_no_token_cargo_log" ]]; then
  cat "$publish_no_token_cargo_log" >&2
  fail "publish mode without a token should not run cargo publish."
fi

if [[ -s "$publish_no_token_curl_log" ]]; then
  cat "$publish_no_token_curl_log" >&2
  fail "publish mode without a token should not query crates.io."
fi

publish_exists_file="${work_dir}/publish-existing-crates.txt"
publish_output="${work_dir}/publish-output.txt"
publish_curl_log="${work_dir}/publish-curl.log"
publish_cargo_log="${work_dir}/publish-cargo.log"
publish_expected_cargo_log="${work_dir}/publish-expected-cargo.log"
: > "$publish_exists_file"
: > "$publish_curl_log"
: > "$publish_cargo_log"
run_publish_script "" "$dev_build_metadata" "$publish_exists_file" \
  "$publish_curl_log" "$publish_cargo_log" "mock-token" \
  > "$publish_output" 2>&1

cat > "$publish_expected_cargo_log" << 'EXPECTED'
publish --locked --no-verify --package mock-dev --package mock-build --package nautilus-blockchain --package nautilus-cli --package mock-root
EXPECTED

if ! cmp -s "$publish_expected_cargo_log" "$publish_cargo_log"; then
  echo "expected cargo commands:" >&2
  cat "$publish_expected_cargo_log" >&2
  echo "actual cargo commands:" >&2
  cat "$publish_cargo_log" >&2
  fail "publish mode did not send one batch containing all missing crates."
fi
assert_contains "$publish_output" "Finished publishing Cargo crates." \
  "publish mode did not finish successfully."
assert_not_contains "$publish_output" "Cargo published consumer graph is valid" \
  "publish mode should rely on the required unprivileged preflight."

awk '
  /^https:\/\/crates\.io\/api\/v1\/crates\// {
    if (requests && !paced) exit 1
    requests++
    paced = 0
  }
  /^sleep 1$/ { paced = 1 }
  END { if (requests < 2) exit 1 }
' "$publish_curl_log" || fail "Publish must pace repeated crates.io API calls."

retry_exists_file="${work_dir}/retry-existing-crates.txt"
retry_cargo_log="${work_dir}/retry-cargo.log"
retry_curl_log="${work_dir}/retry-curl.log"
retry_output="${work_dir}/retry-output.txt"
retry_expected_cargo_log="${work_dir}/retry-expected-cargo.log"
: > "$retry_exists_file"
MOCK_PUBLISH_FAIL_AFTER=mock-dev MOCK_EXPECTED_SLEEP=2 \
  CARGO_PUBLISH_ATTEMPTS=2 CARGO_PUBLISH_RETRY_DELAY_SECONDS=1 \
  run_publish_script "" "$dev_build_metadata" "$retry_exists_file" \
  "$retry_curl_log" "$retry_cargo_log" "mock-token" > "$retry_output" 2>&1

cat "$publish_expected_cargo_log" > "$retry_expected_cargo_log"
cat >> "$retry_expected_cargo_log" << 'EXPECTED'
publish --locked --no-verify --package mock-build --package nautilus-blockchain --package nautilus-cli --package mock-root
EXPECTED
diff -u "$retry_expected_cargo_log" "$retry_cargo_log" || fail "Retry must batch only missing crates."
cmp "$publish_exists_file" "$retry_exists_file" || fail "Retry must finish publishing the release."
assert_contains "$retry_curl_log" "https://index.crates.io/mo/ck/mock-dev" \
  "Retry must verify that the previously uploaded dependency is indexed."

confirmed_exists_file="${work_dir}/confirmed-existing-crates.txt"
confirmed_cargo_log="${work_dir}/confirmed-cargo.log"
confirmed_curl_log="${work_dir}/confirmed-curl.log"
confirmed_output="${work_dir}/confirmed-output.txt"
confirmed_expected_cargo_log="${work_dir}/confirmed-expected-cargo.log"
printf 'mock-dev 1.0.0\n' > "$confirmed_exists_file"
if ! MOCK_REGISTRY_LAG=retry MOCK_PUBLISH_FAIL_AFTER=mock-build MOCK_EXPECTED_SLEEP=2 \
  CARGO_PUBLISH_ATTEMPTS=2 CARGO_PUBLISH_RETRY_DELAY_SECONDS=1 \
  run_publish_script "" "$dev_build_metadata" "$confirmed_exists_file" \
  "$confirmed_curl_log" "$confirmed_cargo_log" "mock-token" > "$confirmed_output" 2>&1; then
  cat "$confirmed_output" >&2
  fail "Retry must succeed when the registry loses visibility of a confirmed version."
fi
tail -1 "$retry_expected_cargo_log" > "$confirmed_expected_cargo_log"
cat >> "$confirmed_expected_cargo_log" << 'EXPECTED'
publish --locked --no-verify --package nautilus-blockchain --package nautilus-cli --package mock-root
EXPECTED
diff -u "$confirmed_expected_cargo_log" "$confirmed_cargo_log" ||
  fail "Retry must exclude the previously confirmed version and the partial upload."
cmp "$publish_exists_file" "$confirmed_exists_file" || fail "Retry must finish publishing the release."

for lag in index api; do
  lag_exists_file="${work_dir}/${lag}-lag-existing-crates.txt"
  lag_cargo_log="${work_dir}/${lag}-lag-cargo.log"
  lag_curl_log="${work_dir}/${lag}-lag-curl.log"
  lag_output="${work_dir}/${lag}-lag-output.txt"
  printf 'mock-dev 1.0.0\n' > "$lag_exists_file"
  if ! MOCK_REGISTRY_LAG="$lag" \
    CARGO_PUBLISH_ATTEMPTS=1 CARGO_PUBLISH_POLL_SECONDS=1 \
    run_publish_script "" "$dev_build_metadata" "$lag_exists_file" \
    "$lag_curl_log" "$lag_cargo_log" "mock-token" > "$lag_output" 2>&1; then
    cat "$lag_output" >&2
    fail "Publish must recover from ${lag} lag for an already uploaded version."
  fi
  tail -1 "$retry_expected_cargo_log" | diff -u - "$lag_cargo_log" ||
    fail "Publish must exclude the uploaded version despite ${lag} lag."
  cmp "$publish_exists_file" "$lag_exists_file" || fail "Publish must finish despite ${lag} lag."
done

for endpoint in api index; do
  transfer_exists_file="${work_dir}/${endpoint}-transfer-existing-crates.txt"
  transfer_cargo_log="${work_dir}/${endpoint}-transfer-cargo.log"
  transfer_curl_log="${work_dir}/${endpoint}-transfer-curl.log"
  transfer_output="${work_dir}/${endpoint}-transfer-output.txt"
  printf 'mock-dev 1.0.0\n' > "$transfer_exists_file"
  if MOCK_TRANSFER_FAILURE="$endpoint" MOCK_REGISTRY_LAG=api CARGO_PUBLISH_ATTEMPTS=1 \
    run_publish_script "" "$dev_build_metadata" "$transfer_exists_file" \
    "$transfer_curl_log" "$transfer_cargo_log" "mock-token" > "$transfer_output" 2>&1; then
    fail "Publish must stop after an incomplete ${endpoint} response."
  fi
  assert_contains "$transfer_output" "transfer failed for mock-dev 1.0.0 (curl exit 18)" \
    "Publish must report the failed registry transfer."
  if [[ -s "$transfer_cargo_log" ]]; then
    fail "A failed ${endpoint} transfer must stop the batch before Cargo runs."
  fi
done

git_only_metadata="${work_dir}/git-only-metadata.json"
write_git_only_metadata "$git_only_metadata"
git_only_output="${work_dir}/git-only-output.txt"
git_only_curl_log="${work_dir}/git-only-curl.log"
: > "$git_only_curl_log"
set +e
run_publish_check "$git_only_metadata" "$exists_file" "$git_only_curl_log" \
  > "$git_only_output" 2>&1
git_only_status=$?
set -e

if [[ "$git_only_status" -eq 0 ]]; then
  fail "git-only dependency reachable during packaging should fail."
fi
assert_contains "$git_only_output" "Publishable crates must resolve dependencies from crates.io." \
  "git-only dependency failure did not explain the crates.io source requirement."
assert_contains "$git_only_output" "git+https://github.com/example/ecgfp5" \
  "git-only dependency failure did not print the blocked source."
assert_not_contains "$git_only_output" "Cargo crate publish plan is valid." \
  "git-only dependency failure should not report a valid publish plan."

if [[ -s "$git_only_curl_log" ]]; then
  cat "$git_only_curl_log" >&2
  fail "git-only dependency source failure should not query crates.io versions."
fi

cycle_metadata="${work_dir}/cycle-metadata.json"
write_cycle_metadata "$cycle_metadata"
cycle_output="${work_dir}/cycle-output.txt"
cycle_curl_log="${work_dir}/cycle-curl.log"
: > "$cycle_curl_log"
set +e
run_publish_check "$cycle_metadata" "$exists_file" "$cycle_curl_log" \
  > "$cycle_output" 2>&1
cycle_status=$?
set -e

if [[ "$cycle_status" -eq 0 ]]; then
  fail "cyclic publishable path dependencies should fail."
fi
assert_contains "$cycle_output" "unable to sort publishable crates" \
  "cycle failure did not report the topological sort error."
assert_contains "$cycle_output" "mock-cycle-a waits for mock-cycle-b" \
  "cycle failure did not report the first blocked crate."
assert_contains "$cycle_output" "mock-cycle-b waits for mock-cycle-a" \
  "cycle failure did not report the second blocked crate."

if [[ -s "$cycle_curl_log" ]]; then
  cat "$cycle_curl_log" >&2
  fail "cycle failure should not query crates.io versions."
fi

empty_plan_metadata="${work_dir}/empty-plan-metadata.json"
write_empty_plan_metadata "$empty_plan_metadata"
empty_plan_output="${work_dir}/empty-plan-output.txt"
empty_plan_curl_log="${work_dir}/empty-plan-curl.log"
: > "$empty_plan_curl_log"
set +e
run_publish_check "$empty_plan_metadata" "$exists_file" "$empty_plan_curl_log" \
  > "$empty_plan_output" 2>&1
empty_plan_status=$?
set -e

if [[ "$empty_plan_status" -eq 0 ]]; then
  fail "metadata with no publishable workspace crates should fail."
fi
assert_contains "$empty_plan_output" "No publishable workspace crates found." \
  "empty publish plan failure did not report the missing publishable crates."

if [[ -s "$empty_plan_curl_log" ]]; then
  cat "$empty_plan_curl_log" >&2
  fail "empty publish plan failure should not query crates.io versions."
fi

blocked_dependency_metadata="${work_dir}/blocked-dependency-metadata.json"
write_crates_io_dependency_metadata "$blocked_dependency_metadata"
blocked_dependency_output="${work_dir}/blocked-dependency-output.txt"
blocked_dependency_curl_log="${work_dir}/blocked-dependency-curl.log"
: > "$blocked_dependency_curl_log"
set +e
run_publish_check "$blocked_dependency_metadata" "$exists_file" "$blocked_dependency_curl_log" \
  > "$blocked_dependency_output" 2>&1
blocked_dependency_status=$?
set -e

if [[ "$blocked_dependency_status" -eq 0 ]]; then
  fail "publish=false path dependency absent from crates.io should fail."
fi
assert_contains "$blocked_dependency_output" \
  "mock-existing-private 0.3.0 is marked publish=false and is absent from crates.io." \
  "blocked dependency failure did not explain the missing crates.io version."
assert_contains "$blocked_dependency_curl_log" \
  "https://crates.io/api/v1/crates/mock-existing-private/0.3.0" \
  "blocked dependency failure did not check the local dependency version on crates.io."

printf '%s\n' "mock-existing-private 0.3.0 503" > "$error_file"
registry_error_output="${work_dir}/registry-error-output.txt"
registry_error_curl_log="${work_dir}/registry-error-curl.log"
: > "$registry_error_curl_log"
set +e
run_publish_check "$blocked_dependency_metadata" "$exists_file" "$registry_error_curl_log" \
  > "$registry_error_output" 2>&1
registry_error_status=$?
set -e

if [[ "$registry_error_status" -ne 2 ]]; then
  fail "crates.io HTTP error exit status was ${registry_error_status}, expected 2."
fi
assert_contains "$registry_error_output" \
  "crates.io lookup failed for mock-existing-private 0.3.0 (HTTP 503)." \
  "crates.io HTTP error did not surface the registry lookup failure."
: > "$error_file"

printf '%s\n' "mock-existing-private 0.3.0" > "$exists_file"
crates_io_metadata="${work_dir}/crates-io-dependency-metadata.json"
write_crates_io_dependency_metadata "$crates_io_metadata"
crates_io_output="${work_dir}/crates-io-dependency-output.txt"
crates_io_curl_log="${work_dir}/crates-io-dependency-curl.log"
: > "$crates_io_curl_log"
run_publish_check "$crates_io_metadata" "$exists_file" "$crates_io_curl_log" \
  > "$crates_io_output" 2>&1

assert_contains "$crates_io_output" $'1. mock-public\t1.0.0' \
  "valid publish plan did not include the publishable crate."
assert_contains "$crates_io_output" "Cargo crate publish plan is valid." \
  "valid publish plan with an existing crates.io dependency should pass."
assert_contains "$crates_io_curl_log" \
  "https://crates.io/api/v1/crates/mock-existing-private/0.3.0" \
  "valid publish plan did not check the local dependency version on crates.io."

echo "publish cargo crates check tests passed"
