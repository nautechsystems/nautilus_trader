#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "${script_dir}/../.." && pwd)"
work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT

fail() {
  echo "::error::$1" >&2
  exit 1
}

assert_file() {
  if [[ ! -f "$1" ]]; then
    fail "Expected file $1"
  fi
}

assert_absent() {
  if [[ -e "$1" ]]; then
    fail "Expected $1 to be absent"
  fi
}

assert_line() {
  if ! grep -Fxq "$2" "$1"; then
    fail "Expected exact line '$2' in $1"
  fi
}

run_expect_failure() {
  local output=$1
  shift
  local status

  set +e
  "$@" > "$output" 2>&1
  status=$?
  set -e
  if [[ "$status" -eq 0 ]]; then
    fail "Expected command to fail: $*"
  fi
}

run_expect_success() {
  local output=$1
  shift
  local status

  if "$@" > "$output" 2>&1; then
    return
  else
    status=$?
  fi

  cat "$output" >&2
  fail "Expected command to pass with status $status: $*"
}

test_policy_and_version() {
  local case_dir="${work_dir}/policy"
  local output="${case_dir}/output"
  local base_version
  local version

  base_version="$(awk -F '"' '/^version = / { print $2; exit }' "${repo_root}/python/pyproject.toml" |
    sed -E 's/(\.dev[0-9]{8}(\+[0-9]+)?|a[0-9]{8})$//')"
  version="${base_version}.dev20260803+451"

  mkdir -p "$case_dir"
  [[ "$(bash "${repo_root}/scripts/ci/publish-wheels-policy.bash" pull_request test-ci)" == "none" ]] ||
    fail "Pull requests must not publish"
  [[ "$(bash "${repo_root}/scripts/ci/publish-wheels-policy.bash" push develop)" == "development" ]] ||
    fail "Develop push must use development publication"
  [[ "$(bash "${repo_root}/scripts/ci/publish-wheels-policy.bash" push test-ci)" == "none" ]] ||
    fail "Test-ci push must not publish"
  [[ "$(bash "${repo_root}/scripts/ci/release-version-policy.bash" 2.0.0)" == "release" ]] ||
    fail "Final version must use release policy"
  [[ "$(bash "${repo_root}/scripts/ci/release-version-policy.bash" 2.0.0rc3)" == "prerelease" ]] ||
    fail "Release candidate must use prerelease policy"
  [[ "$(bash "${repo_root}/scripts/ci/release-version-policy.bash" 2.0.0a1)" == "prerelease" ]] ||
    fail "Alpha version must use prerelease policy"
  [[ "$(bash "${repo_root}/scripts/ci/release-version-policy.bash" 2.0.0b2)" == "prerelease" ]] ||
    fail "Beta version must use prerelease policy"
  run_expect_failure "$output" bash "${repo_root}/scripts/ci/release-version-policy.bash" \
    2.0.0rc3.dev20260803

  (
    cd "$repo_root"
    EVENT_NAME=push \
      REF_NAME=test-ci \
      GITHUB_RUN_NUMBER=451 \
      PUBLISH_DATE=20260803 \
      GITHUB_OUTPUT="$output" \
      bash scripts/ci/plan-wheel-publication.bash
  )
  assert_line "$output" "publish_r2=false"
  assert_line "$output" "publish_development=false"
  assert_line "$output" "publish_environment="
  assert_line "$output" "wheel_matrix=none"
  assert_line "$output" "wheel_version="

  : > "$output"
  (
    cd "$repo_root"
    EVENT_NAME=push \
      REF_NAME=develop \
      GITHUB_RUN_NUMBER=451 \
      PUBLISH_DATE=20260803 \
      GITHUB_OUTPUT="$output" \
      bash scripts/ci/plan-wheel-publication.bash
  )
  assert_line "$output" "publish_r2=true"
  assert_line "$output" "publish_development=true"
  assert_line "$output" "publish_environment=r2-develop"
  assert_line "$output" "wheel_matrix=development"
  assert_line "$output" "wheel_version=${version}"

  mkdir -p "${case_dir}/package"
  cp "${repo_root}/python/pyproject.toml" "${case_dir}/package/pyproject.toml"
  (
    cd "${case_dir}/package"
    GITHUB_REF_NAME=develop \
      PUBLISH_WHEEL_VERSION="$version" \
      bash "${repo_root}/scripts/ci/update-pyproject-version.sh"
  )
  assert_line "${case_dir}/package/pyproject.toml" "version = \"${version}\""
}

test_security_gate() {
  local case_dir="${work_dir}/security"
  local mock_bin="${case_dir}/bin"
  local output="${case_dir}/output"
  local accepted_override='1970-01-01T00:03:20Z@1111111111111111111111111111111111111111'
  local accepted_override_expiry="${accepted_override%%@*}"
  local accepted_override_sha="${accepted_override#*@}"
  local accepted_override_warning="::warning::Security gate override accepted for ${accepted_override_sha}"
  accepted_override_warning+=" until ${accepted_override_expiry}"

  mkdir -p "$mock_bin"
  cat > "${mock_bin}/date" << 'MOCK'
#!/usr/bin/env bash
set -euo pipefail
if [[ "$*" == "-u +%s" ]]; then
  echo 100
  exit 0
fi

timestamp=""
if [[ "${1:-}" == "-u" && "${2:-}" == "-d" && "${4:-}" == "+%s" ]]; then
  if [[ "${MOCK_DATE_GNU_FAIL:-false}" == "true" ]]; then
    exit 1
  fi
  timestamp="${3:-}"
elif [[ "${1:-}" == "-j" && "${2:-}" == "-u" && "${3:-}" == "-f" &&
  "${4:-}" == "%Y-%m-%dT%H:%M:%SZ" && "${6:-}" == "+%s" ]]; then
  timestamp="${5:-}"
else
  exit 1
fi

case "$timestamp" in
  1970-01-01T00:00:50Z) echo 50 ;;
  1970-01-01T00:01:40Z) echo 100 ;;
  1970-01-01T00:03:20Z) echo 200 ;;
  1970-01-01T02:01:40Z) echo 7300 ;;
  1970-01-01T02:01:41Z) echo 7301 ;;
  1970-01-01T03:00:00Z) echo 10800 ;;
  *) exit 1 ;;
esac
MOCK
  chmod +x "${mock_bin}/date"

  run_override_check() {
    : > "${case_dir}/gate-output"
    PATH="${mock_bin}:$PATH" \
      GITHUB_OUTPUT="${case_dir}/gate-output" \
      GITHUB_SHA=1111111111111111111111111111111111111111 \
      GITHUB_EVENT_NAME="${2:-push}" \
      GITHUB_REF="${3:-refs/heads/develop}" \
      SECURITY_GATE_OVERRIDE="${1:-}" \
      bash "${repo_root}/scripts/ci/check-security-gate-override.bash"
  }

  local override
  local ref
  for ref in refs/heads/develop refs/heads/nightly refs/heads/master; do
    for override in \
      "" \
      disabled \
      malformed \
      2999-01-01T00:00:00Z \
      '1970-01-01T00:00:50Z@1111111111111111111111111111111111111111' \
      '1970-01-01T00:01:40Z@1111111111111111111111111111111111111111' \
      '1970-01-01T02:01:41Z@1111111111111111111111111111111111111111' \
      '1970-01-01T03:00:00Z@1111111111111111111111111111111111111111' \
      '1970-01-01T00:03:20Z@2222222222222222222222222222222222222222' \
      '1970-02-30T00:00:00Z@1111111111111111111111111111111111111111'; do
      run_expect_success "$output" run_override_check "$override" push "$ref"
      assert_line "${case_dir}/gate-output" "override_active=false"

      EVENT_NAME=push \
        FORCE_SECURITY_AUDIT=true \
        SKIP_SECURITY_AUDIT="$(sed -n 's/^override_active=//p' "${case_dir}/gate-output")" \
        GITHUB_OUTPUT="$output" \
        bash "${repo_root}/scripts/ci/security-audit-gate.sh"
      assert_line "$output" "audit_needed=true"
    done
  done

  local event
  for event in pull_request schedule workflow_dispatch; do
    for ref in refs/heads/develop refs/heads/nightly refs/heads/master; do
      run_expect_success "$output" run_override_check "$accepted_override" "$event" "$ref"
      assert_line "${case_dir}/gate-output" "override_active=false"
    done
  done

  for ref in refs/heads/test-ci refs/heads/test-pre-commit refs/heads/test-security; do
    run_expect_success "$output" run_override_check "$accepted_override" push "$ref"
    assert_line "${case_dir}/gate-output" "override_active=false"
  done

  for ref in refs/heads/develop refs/heads/nightly refs/heads/master; do
    run_expect_success "$output" run_override_check "$accepted_override" push "$ref"
    assert_line "${case_dir}/gate-output" "override_active=true"
    assert_line "$output" "$accepted_override_warning"
  done

  MOCK_DATE_GNU_FAIL=true run_expect_success "$output" run_override_check "$accepted_override"
  assert_line "${case_dir}/gate-output" "override_active=true"
  assert_line "$output" "$accepted_override_warning"

  run_expect_success "$output" run_override_check \
    '1970-01-01T02:01:40Z@1111111111111111111111111111111111111111'
  assert_line "${case_dir}/gate-output" "override_active=true"

  : > "$output"
  EVENT_NAME=push \
    FORCE_SECURITY_AUDIT=true \
    SKIP_SECURITY_AUDIT="$(sed -n 's/^override_active=//p' "${case_dir}/gate-output")" \
    GITHUB_OUTPUT="$output" \
    bash "${repo_root}/scripts/ci/security-audit-gate.sh"
  assert_line "$output" "audit_needed=false"

  : > "$output"
  EVENT_NAME=push \
    FORCE_SECURITY_AUDIT=true \
    GITHUB_OUTPUT="$output" \
    bash "${repo_root}/scripts/ci/security-audit-gate.sh"
  assert_line "$output" "audit_needed=true"

  : > "$output"
  EVENT_NAME=push \
    SKIP_SECURITY_AUDIT=true \
    GITHUB_OUTPUT="$output" \
    bash "${repo_root}/scripts/ci/security-audit-gate.sh"
  assert_line "$output" "audit_needed=false"

  local gate_repo="${case_dir}/gate-repo"
  local base
  local head

  git init -q "$gate_repo"
  git -C "$gate_repo" config user.name Test
  git -C "$gate_repo" config user.email test@example.com
  git -C "$gate_repo" config commit.gpgsign false
  printf 'base\n' > "${gate_repo}/README.md"
  git -C "$gate_repo" add README.md
  git -C "$gate_repo" commit -qm base
  base="$(git -C "$gate_repo" rev-parse HEAD)"
  printf 'documentation change\n' >> "${gate_repo}/README.md"
  git -C "$gate_repo" commit -qam documentation
  head="$(git -C "$gate_repo" rev-parse HEAD)"

  : > "$output"
  (
    cd "$gate_repo"
    EVENT_NAME=push \
      PUSH_BEFORE_SHA="$base" \
      PUSH_AFTER_SHA="$head" \
      GITHUB_OUTPUT="$output" \
      bash "${repo_root}/scripts/ci/security-audit-gate.sh"
  )
  assert_line "$output" "audit_needed=false"

  base="$head"
  printf 'version = 1\n' > "${gate_repo}/tools.toml"
  git -C "$gate_repo" add tools.toml
  git -C "$gate_repo" commit -qm tooling
  head="$(git -C "$gate_repo" rev-parse HEAD)"

  : > "$output"
  (
    cd "$gate_repo"
    EVENT_NAME=push \
      PUSH_BEFORE_SHA="$base" \
      PUSH_AFTER_SHA="$head" \
      GITHUB_OUTPUT="$output" \
      bash "${repo_root}/scripts/ci/security-audit-gate.sh"
  )
  assert_line "$output" "audit_needed=true"
}

test_nightly_security_gate() {
  local case_dir="${work_dir}/nightly-security"
  local output="${case_dir}/output"
  mkdir -p "$case_dir"

  awk '
    /^      - name: Require successful security gate$/ { step = 1; next }
    step && /^        run: \|$/ { body = 1; next }
    body && /^          / { sub(/^          /, ""); print; next }
    body { exit }
  ' "${repo_root}/.github/workflows/build.yml" > "${case_dir}/gate.bash"
  [[ -s "${case_dir}/gate.bash" ]] || fail "Nightly security gate step is missing"

  run_nightly_check() {
    OVERRIDE_ACTIVE="$1" \
      CARGO_AUDIT_OUTCOME="$2" \
      OSV_SCAN_OUTCOME="$3" \
      OSV_SEVERITY_OUTCOME="$4" \
      bash -e "${case_dir}/gate.bash"
  }

  run_expect_success "$output" run_nightly_check true skipped skipped skipped
  assert_line "$output" "Security audits skipped by override"
  run_expect_success "$output" run_nightly_check false success success skipped
  run_expect_success "$output" run_nightly_check false success failure success

  local outcomes
  local cargo
  local osv
  local severity
  for outcomes in \
    'failure success skipped' \
    'success failure failure' \
    'skipped skipped skipped'; do
    read -r cargo osv severity <<< "$outcomes"
    run_expect_failure "$output" run_nightly_check false "$cargo" "$osv" "$severity"
    assert_line "$output" "::error::Nightly security gate failed"
  done
}

test_release_security_gate() {
  local case_dir="${work_dir}/release-security"
  local output="${case_dir}/output"
  local mock_bin="${case_dir}/bin"
  mkdir -p "$mock_bin"

  awk '
    /^  cargo-deny:$/ { job = 1; next }
    job && /^      - name: Run cargo-deny / { step = 1; next }
    step && /^        run: \|$/ { body = 1; next }
    body && /^          / { sub(/^          /, ""); print; next }
    body { exit }
  ' "${repo_root}/.github/workflows/build.yml" > "${case_dir}/gate.bash"
  [[ -s "${case_dir}/gate.bash" ]] || fail "Release cargo-deny step is missing"

  cat > "${mock_bin}/cargo" << 'MOCK'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$CARGO_LOG"
if [[ "$*" == "${MOCK_CARGO_FAILURE:-}" ]]; then
  exit 1
fi
MOCK
  chmod +x "${mock_bin}/cargo"

  run_release_check() {
    : > "${case_dir}/cargo.log"
    PATH="${mock_bin}:$PATH" \
      CARGO_LOG="${case_dir}/cargo.log" \
      OVERRIDE_ACTIVE="$1" \
      MOCK_CARGO_FAILURE="${2:-}" \
      bash -e "${case_dir}/gate.bash"
  }

  local root_command='deny --all-features check'
  local fuzz_command='deny --manifest-path crates/adapters/lighter/fuzz/pornin/Cargo.toml'
  fuzz_command+=' --config .cargo/deny-fuzz.toml --locked --all-features check'
  local override
  local checks
  for override in true false ''; do
    checks='licenses sources bans'
    if [[ "$override" != true ]]; then
      checks="advisories ${checks}"
    fi
    printf '%s\n' "${root_command} ${checks}" "${fuzz_command} ${checks}" > "${case_dir}/expected"
    run_expect_success "$output" run_release_check "$override"
    cmp "${case_dir}/expected" "${case_dir}/cargo.log" || fail "Unexpected cargo-deny checks"

    run_expect_failure "$output" run_release_check "$override" "${root_command} ${checks}"
    printf '%s\n' "${root_command} ${checks}" > "${case_dir}/expected"
    cmp "${case_dir}/expected" "${case_dir}/cargo.log" || fail "Root cargo-deny failure did not stop"

    run_expect_failure "$output" run_release_check "$override" "${fuzz_command} ${checks}"
    printf '%s\n' "${root_command} ${checks}" "${fuzz_command} ${checks}" > "${case_dir}/expected"
    cmp "${case_dir}/expected" "${case_dir}/cargo.log" || fail "Unexpected cargo-deny checks"
  done
}

test_sha256_portability() {
  local case_dir="${work_dir}/sha256-portability"
  local fallback_bin="${case_dir}/bin"
  local expected
  local actual

  mkdir -p "$fallback_bin"
  ln -s "$(command -v awk)" "${fallback_bin}/awk"
  ln -s "$(command -v shasum)" "${fallback_bin}/shasum"
  printf 'portable sha256\n' > "${case_dir}/input"
  expected="$(shasum -a 256 "${case_dir}/input" | awk '{ print $1 }')"
  actual="$(
    PATH="$fallback_bin" /bin/bash \
      "${repo_root}/scripts/ci/publish-wheels-sha256.bash" "${case_dir}/input"
  )"
  [[ "$actual" == "$expected" ]] || fail "shasum fallback produced ${actual}, expected ${expected}"
}

create_development_wheels() {
  local dist=$1
  local version=$2
  local python_tag

  mkdir -p "$dist"
  for python_tag in cp313 cp314 cp315; do
    printf '%s-%s\n' "$python_tag" "$version" > "${dist}/nautilus_trader-${version}-${python_tag}-${python_tag}-manylinux_2_34_x86_64.whl"
  done
}

create_full_wheels() {
  local dist=$1
  local version=$2
  local python_tag

  mkdir -p "$dist"
  for python_tag in cp313 cp314 cp315; do
    printf '%s-%s-linux-x86\n' "$version" "$python_tag" > "${dist}/nautilus_trader-${version}-${python_tag}-${python_tag}-manylinux_2_34_x86_64.whl"
    printf '%s-%s-linux-arm\n' "$version" "$python_tag" > "${dist}/nautilus_trader-${version}-${python_tag}-${python_tag}-manylinux_2_35_aarch64.whl"
    printf '%s-%s-macos\n' "$version" "$python_tag" > "${dist}/nautilus_trader-${version}-${python_tag}-${python_tag}-macosx_11_0_arm64.whl"
    printf '%s-%s-windows\n' "$version" "$python_tag" > "${dist}/nautilus_trader-${version}-${python_tag}-${python_tag}-win_amd64.whl"
  done
}

test_artifact_matrix() {
  local python_tag
  local version="2.0.0rc3.dev20260803+451"
  local valid="${work_dir}/matrix-valid"
  local missing="${work_dir}/matrix-missing"
  local mixed="${work_dir}/matrix-mixed"
  local extra="${work_dir}/matrix-extra"
  local nightly="${work_dir}/matrix-nightly"
  local stable="${work_dir}/matrix-stable"
  local output="${work_dir}/matrix-output"

  create_development_wheels "${valid}/dist" "$version"
  (
    cd "$valid"
    PUBLISH_WHEEL_VERSION="$version" PUBLISH_WHEEL_MATRIX=development \
      bash "${repo_root}/scripts/ci/validate-wheel-artifacts.bash" manifest
  )
  [[ "$(wc -l < "${valid}/manifest" | tr -d ' ')" == "3" ]] || fail "Valid matrix must have three wheels"

  for python_tag in cp313 cp314 cp315; do
    create_development_wheels "${missing}/${python_tag}/dist" "$version"
    rm "${missing}/${python_tag}/dist/nautilus_trader-${version}-${python_tag}-${python_tag}-manylinux_2_34_x86_64.whl"
    run_expect_failure "$output" bash -c \
      "cd '$missing/$python_tag' && PUBLISH_WHEEL_VERSION='$version' PUBLISH_WHEEL_MATRIX=development bash '$repo_root/scripts/ci/validate-wheel-artifacts.bash' manifest"
  done

  create_development_wheels "${mixed}/dist" "$version"
  mv "${mixed}/dist/nautilus_trader-${version}-cp314-cp314-manylinux_2_34_x86_64.whl" \
    "${mixed}/dist/nautilus_trader-2.0.0rc3.dev20260803+452-cp314-cp314-manylinux_2_34_x86_64.whl"
  run_expect_failure "$output" bash -c \
    "cd '$mixed' && PUBLISH_WHEEL_VERSION='$version' PUBLISH_WHEEL_MATRIX=development bash '$repo_root/scripts/ci/validate-wheel-artifacts.bash' manifest"

  create_development_wheels "${extra}/dist" "$version"
  printf 'extra\n' > "${extra}/dist/nautilus_trader-${version}-cp311-cp311-manylinux_2_34_x86_64.whl"
  run_expect_failure "$output" bash -c \
    "cd '$extra' && PUBLISH_WHEEL_VERSION='$version' PUBLISH_WHEEL_MATRIX=development bash '$repo_root/scripts/ci/validate-wheel-artifacts.bash' manifest"

  create_full_wheels "${nightly}/dist" "2.0.0rc3.dev20260803"
  (
    cd "$nightly"
    PUBLISH_WHEEL_VERSION=2.0.0rc3.dev20260803 PUBLISH_WHEEL_MATRIX=nightly \
      bash "${repo_root}/scripts/ci/validate-wheel-artifacts.bash" manifest
  )
  [[ "$(wc -l < "${nightly}/manifest" | tr -d ' ')" == "12" ]] ||
    fail "Valid nightly matrix must have twelve wheels"

  create_full_wheels "${stable}/dist" "2.0.0rc3"
  (
    cd "$stable"
    PUBLISH_WHEEL_VERSION=2.0.0rc3 PUBLISH_WHEEL_MATRIX=stable \
      bash "${repo_root}/scripts/ci/validate-wheel-artifacts.bash" manifest
  )
  [[ "$(wc -l < "${stable}/manifest" | tr -d ' ')" == "12" ]] ||
    fail "Valid stable matrix must have twelve wheels"

  run_expect_failure "$output" bash -c \
    "cd '$stable' && PUBLISH_WHEEL_VERSION='2.0.0rc3.dev20260803' PUBLISH_WHEEL_MATRIX=stable bash '$repo_root/scripts/ci/validate-wheel-artifacts.bash' manifest"
}

create_r2_mocks() {
  local mock_bin=$1

  mkdir -p "$mock_bin"
  cat > "${mock_bin}/aws" << 'MOCK'
#!/usr/bin/env bash
set -euo pipefail

if [[ "${1:-}" == "--version" ]]; then
  echo "aws-cli/mock"
  exit 0
fi
operation=$2
source_path=${3:-}
destination_path=${4:-}
root="${MOCK_R2_ROOT:?}"
expected_base="s3://${CLOUDFLARE_R2_BUCKET_NAME:?}/${CLOUDFLARE_R2_PREFIX:?}/"
competing_boundary="${MOCK_R2_COMPETING_BOUNDARY:-index-write}"

run_competitor() {
  if [[ -n "${MOCK_R2_COMPETING_CASE:-}" && ! -f "${MOCK_R2_COMPETING_CASE}/completed" ]]; then
    MOCK_R2_COMPETING_CASE= run_transaction "$MOCK_R2_COMPETING_CASE" \
      "${MOCK_R2_COMPETING_VERSION:-2.0.0}" '' '' "${MOCK_R2_COMPETING_MATRIX:-stable}" \
      > "${MOCK_R2_COMPETING_CASE}/output" 2>&1
    touch "${MOCK_R2_COMPETING_CASE}/completed"
  fi
}

if [[ "$1" == "s3api" ]]; then
  shift 2
  bucket=''
  key=''
  body=''
  condition=''
  etag=''
  output=''
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --bucket) bucket=$2; shift 2 ;;
      --key) key=$2; shift 2 ;;
      --body) body=$2; shift 2 ;;
      --if-match|--if-none-match) condition=$1; etag=$2; shift 2 ;;
      --endpoint-url=*) shift ;;
      --query|--output|--content-type|--cache-control|--cli-connect-timeout|--cli-read-timeout)
        shift 2 ;;
      *) output=$1; shift ;;
    esac
  done
  [[ "$bucket" == "$CLOUDFLARE_R2_BUCKET_NAME" ]] || exit 92
  filename="${key#"${CLOUDFLARE_R2_PREFIX}/"}"
  [[ "$key" == "${CLOUDFLARE_R2_PREFIX}/$filename" ]] || exit 92

  if [[ "$filename" != "index.html" ]]; then
    [[ "$operation" == "put-object" && "$filename" == nautilus_trader-*.whl ]] || exit 95
    if [[ "$competing_boundary" == "wheel-upload" ]]; then
      run_competitor
    fi
    printf '%s\n' "$filename" >> "${MOCK_UV_LOG}.wheel-writes"
    if [[ "$filename" == "${MOCK_R2_FAIL_UPLOAD:-}" ]]; then
      exit 97
    fi
    if [[ "$filename" == "${MOCK_R2_COMPETING_WHEEL:-}" ]]; then
      if [[ "${MOCK_R2_COMPETING_WHEEL_BYTES:-}" == "matching" ]]; then
        /bin/cp "$body" "${root}/${filename}"
      else
        printf 'competing-wheel\n' > "${root}/${filename}"
      fi
    fi
    [[ "$condition" == "--if-none-match" && "$etag" == '*' ]] || exit 98
    if [[ -f "${root}/${filename}" ]]; then
      echo 'An error occurred (PreconditionFailed) when calling the PutObject operation' >&2
      exit 254
    fi
    /bin/cp "$body" "${root}/${filename}"
    exit 0
  fi

  if [[ "$operation" == "get-object" ]]; then
    if [[ -f "${MOCK_UV_LOG}.wheel-writes" ]]; then
      if [[ "$competing_boundary" == "index-read" ]]; then
        run_competitor
      fi
      if [[ -n "${MOCK_R2_MISSING_VERIFIED_WHEEL:-}" ]]; then
        /bin/rm "${root}/${MOCK_R2_MISSING_VERIFIED_WHEEL}"
      fi
    fi
    if [[ -n "${MOCK_R2_INDEX_READ_ERROR:-}" ]]; then
      echo 'An error occurred (AccessDenied) when calling the GetObject operation' >&2
      exit 254
    fi
    if [[ ! -f "${root}/index.html" ]]; then
      echo 'An error occurred (NoSuchKey) when calling the GetObject operation' >&2
      exit 254
    fi
    /bin/cp "${root}/index.html" "$output"
    printf '%s\n' "${MOCK_R2_INDEX_ETAG-\"$(cksum < "$output")\"}"
    exit 0
  fi
  [[ "$operation" == "put-object" ]] || exit 95
  if [[ "$competing_boundary" == "index-write" ]]; then
    run_competitor
  fi

  printf '%s\n' "$condition" >> "${MOCK_UV_LOG}.index-writes"
  if [[ "${MOCK_R2_INDEX_CONFLICT:-}" == "always" ]] ||
    { [[ "$condition" == "--if-none-match" ]] && [[ -f "${root}/index.html" ]]; } ||
    { [[ "$condition" == "--if-match" ]] &&
      { [[ ! -f "${root}/index.html" ]] ||
        [[ "$etag" != "\"$(cksum < "${root}/index.html")\"" ]]; }; }; then
    echo 'An error occurred (PreconditionFailed) when calling the PutObject operation' >&2
    exit 254
  fi
  [[ "$condition" == "--if-match" || ("$condition" == "--if-none-match" && "$etag" == '*') ]] || exit 98
  /bin/cp "$body" "${root}/index.html"
  exit 0
fi
if [[ "$1" != "s3" ]]; then
  echo "Unexpected aws command: $*" >&2
  exit 91
fi

local_path() {
  local uri=$1
  if [[ "$uri" != "${expected_base}"* ]]; then
    echo "Refusing unexpected R2 path ${uri}" >&2
    exit 92
  fi
  printf '%s/%s\n' "$root" "${uri#"$expected_base"}"
}

case "$operation" in
  ls)
    if [[ "$source_path" != "$expected_base" && "$source_path" != "${expected_base}index.html" ]]; then
      echo "Refusing unexpected list path ${source_path}" >&2
      exit 92
    fi
    if [[ "$source_path" == "${expected_base}index.html" ]]; then
      [[ -f "${root}/index.html" ]] || exit 1
      printf '2026-08-03 00:00:00 %s index.html\n' "$(wc -c < "${root}/index.html")"
      exit 0
    fi
    for file in "$root"/*; do
      [[ -f "$file" ]] || continue
      printf '2026-08-03 00:00:00 %s %s\n' "$(wc -c < "$file")" "$(basename "$file")"
    done
    ;;
  cp)
    if [[ "$source_path" == s3://* ]]; then
      /bin/cp "$(local_path "$source_path")" "$destination_path"
    elif [[ "$destination_path" == s3://* ]]; then
      if [[ "$competing_boundary" == "wheel-upload" && "$destination_path" == *.whl ]] ||
        [[ "$competing_boundary" == "index-write" && "$destination_path" == "${expected_base}index.html" ]]; then
        run_competitor
      fi
      target="$(local_path "$destination_path")"
      if [[ "$destination_path" == */ ]]; then
        target="${target}$(basename "$source_path")"
      fi
      if [[ -n "${MOCK_R2_FAIL_UPLOAD:-}" && "$(basename "$target")" == "$MOCK_R2_FAIL_UPLOAD" ]]; then
        exit 97
      fi
      /bin/cp "$source_path" "$target"
    else
      echo "Expected one R2 path for cp" >&2
      exit 93
    fi
    ;;
  rm)
    target="$(local_path "$source_path")"
    if [[ -n "${MOCK_R2_FAIL_DELETE:-}" && "$(basename "$target")" == "$MOCK_R2_FAIL_DELETE" ]]; then
      exit 94
    fi
    /bin/rm "$target"
    ;;
  *)
    echo "Unexpected s3 operation ${operation}" >&2
    exit 95
    ;;
esac
MOCK

  cat > "${mock_bin}/curl" << 'MOCK'
#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" != "--connect-timeout" || "${2:-}" != "10" ||
  "${3:-}" != "--max-time" || "${4:-}" != "60" ||
  "${5:-}" != "-fsSLo" || "${7:-}" != "${PUBLISH_WHEELS_INDEX_URL%/}/nautilus-trader/" ]]; then
  echo "Unexpected curl invocation: $*" >&2
  exit 96
fi
printf '%s\n' "$*" >> "${MOCK_UV_LOG:?}.curl"
if [[ "${MOCK_CURL_TIMEOUT:-}" == "always" ]] ||
  { [[ "${MOCK_CURL_TIMEOUT:-}" == "once" ]] && [[ ! -f "${MOCK_UV_LOG}.curl-timed-out" ]]; }; then
  touch "${MOCK_UV_LOG}.curl-timed-out"
  exit 28
fi
/bin/cp "${MOCK_R2_ROOT:?}/index.html" "$6"
MOCK

  cat > "${mock_bin}/uv" << 'MOCK'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "${MOCK_UV_LOG:?}"
if [[ "${1:-}" == "venv" ]]; then
  [[ -z "${UV_HTTP_TIMEOUT:-}" && -z "${UV_HTTP_RETRIES:-}" ]] || exit 98
  destination="${@: -1}"
  mkdir -p "${destination}/bin"
elif [[ "${1:-} ${2:-}" == "pip install" ]]; then
  [[ "${UV_NO_CACHE:-}" == "1" && "${UV_HTTP_TIMEOUT:-}" == "120" && "${UV_HTTP_RETRIES:-}" == "5" ]] || exit 99
  if [[ "${MOCK_UV_INSTALL_FAIL:-}" == "true" ]]; then
    exit 100
  fi
fi
MOCK

  cat > "${mock_bin}/sleep" << 'MOCK'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "${MOCK_UV_LOG:?}.sleep"
exit 0
MOCK

  chmod +x "${mock_bin}/aws" "${mock_bin}/curl" "${mock_bin}/uv" "${mock_bin}/sleep"
}

write_index() {
  local bucket=$1
  local index="${bucket}/index.html"

  {
    echo '<!DOCTYPE html>'
    echo '<html><head><title>NautilusTrader Packages</title></head>'
    echo '<body><h1>Packages for nautilus_trader</h1>'
    for path in "${bucket}"/nautilus_trader-*.whl; do
      [[ -f "$path" ]] || continue
      filename="$(basename "$path")"
      hash="$(bash "${repo_root}/scripts/ci/publish-wheels-sha256.bash" "$path")"
      printf '<a href="%s#sha256=%s">%s</a><br>\n' "$filename" "$hash" "$filename"
    done
    echo '</body></html>'
  } > "$index"
}

prepare_transaction() {
  local case_dir=$1
  local version=$2
  local bucket="${case_dir}/r2"

  mkdir -p "$bucket"
  create_development_wheels "${case_dir}/dist" "$version"
  printf 'old-development\n' > "${bucket}/nautilus_trader-2.0.0rc3.dev20260802+400-cp313-cp313-manylinux_2_34_x86_64.whl"
  printf 'release\n' > "${bucket}/nautilus_trader-2.0.0rc3-cp313-cp313-manylinux_2_34_x86_64.whl"
  printf 'rc-nightly\n' > "${bucket}/nautilus_trader-2.0.0rc3.dev20260802-cp313-cp313-manylinux_2_34_x86_64.whl"
  printf 'alpha-nightly\n' > "${bucket}/nautilus_trader-2.0.0a20260802-cp313-cp313-manylinux_2_34_x86_64.whl"
  printf 'unrelated\n' > "${bucket}/other-object.txt"
  write_index "$bucket"
}

run_transaction() {
  local case_dir=$1
  local version=$2
  local fail_delete=${3:-}
  local fail_upload=${4:-}
  local matrix=${5:-development}
  local mock_bin="${work_dir}/r2-bin"
  local prefix="simple/test-nautilus-trader"

  : > "${case_dir}/uv.log"
  (
    cd "$case_dir"
    unset UV_HTTP_TIMEOUT UV_HTTP_RETRIES
    export AWS_ACCESS_KEY_ID=''
    export AWS_SECRET_ACCESS_KEY=''
    export AWS_SESSION_TOKEN=''
    export AWS_SHARED_CREDENTIALS_FILE=/dev/null
    export AWS_CONFIG_FILE=/dev/null
    export MOCK_R2_ROOT="${case_dir}/r2"
    export MOCK_R2_FAIL_DELETE="$fail_delete"
    export MOCK_R2_FAIL_UPLOAD="$fail_upload"
    export MOCK_UV_LOG="${case_dir}/uv.log"
    export CLOUDFLARE_R2_BUCKET_NAME=test-bucket
    export CLOUDFLARE_R2_PREFIX="$prefix"
    export CLOUDFLARE_R2_URL=https://r2.invalid
    export PUBLISH_WHEELS_INDEX_URL=https://packages.invalid/simple
    export PUBLISH_WHEEL_MATRIX="$matrix"
    export PUBLISH_WHEEL_VERSION="$version"
    export PUBLISH_WHEELS_MANIFEST="${case_dir}/manifest"
    export PUBLISH_WHEELS_DELETE_MANIFEST="${case_dir}/delete"
    export PUBLISH_WHEELS_INDEX_FILE="${case_dir}/generated-index.html"

    bash "${repo_root}/scripts/ci/validate-wheel-artifacts.bash" "${case_dir}/manifest"
    PATH="${mock_bin}:$PATH" bash "${repo_root}/scripts/ci/publish-wheels-r2.bash"
  )
}

test_overlapping_publication() {
  local matrix
  local initial_index
  local boundary
  local case_dir
  local stable_dir
  local version
  local output
  local expected_writes
  local expected
  local indexed

  for matrix in development nightly; do
    for initial_index in existing missing; do
      for boundary in index-read index-write; do
        case_dir="${work_dir}/overlap-${matrix}-${initial_index}-${boundary}"
        stable_dir="${case_dir}/stable"
        output="${case_dir}/output"
        version=2.0.0rc3.dev20260803
        if [[ "$matrix" == "development" ]]; then
          version+='+451'
        fi
        prepare_transaction "$case_dir" "$version"
        if [[ "$matrix" == "nightly" ]]; then
          create_full_wheels "${case_dir}/dist" "$version"
        fi
        if [[ "$initial_index" == "missing" ]]; then
          rm "${case_dir}/r2/index.html"
        fi
        mkdir -p "$stable_dir"
        ln -s "${case_dir}/r2" "${stable_dir}/r2"
        create_full_wheels "${stable_dir}/dist" 2.0.0
        expected="${case_dir}/expected"
        cp -R "${case_dir}/r2" "$expected"
        if [[ "$matrix" == "development" ]]; then
          rm "${expected}/nautilus_trader-2.0.0rc3.dev20260802+400-"*.whl
        fi
        cp "${case_dir}/dist/"*.whl "${stable_dir}/dist/"*.whl "$expected"
        if [[ "$initial_index" == "missing" ]]; then
          indexed="${case_dir}/indexed"
          mkdir -p "$indexed"
          cp "${case_dir}/dist/"*.whl "${stable_dir}/dist/"*.whl "$indexed"
          write_index "$indexed"
          cp "${indexed}/index.html" "$expected"
        else
          write_index "$expected"
        fi

        (
          export repo_root work_dir
          export -f run_transaction
          MOCK_R2_COMPETING_CASE="$stable_dir" MOCK_R2_COMPETING_BOUNDARY="$boundary" \
            run_transaction "$case_dir" "$version" '' '' "$matrix"
        ) > "$output" 2>&1 || {
          cat "$output" >&2
          fail "Overlapping publication failed"
        }

        assert_file "${stable_dir}/completed"
        assert_line "${stable_dir}/output" "Wheel publication transaction completed"
        assert_line "$output" "Wheel publication transaction completed"
        diff -r "$expected" "${case_dir}/r2" ||
          fail "Final bucket must contain the expected objects and exact index links"
        [[ "$(wc -l < "${stable_dir}/manifest" | tr -d ' ')" == "12" ]] ||
          fail "Competing stable publication must publish the complete matrix"
        expected_writes=1
        if [[ "$boundary" == "index-write" ]]; then
          expected_writes=2
          assert_line "$output" "Index upload failed, rebuilding from R2 before retrying (1/5)"
        fi
        [[ "$(wc -l < "${case_dir}/uv.log.index-writes" | tr -d ' ')" == "$expected_writes" ]] ||
          fail "Unexpected number of conditional index writes at ${boundary}"
        if [[ "$initial_index" == "missing" && "$boundary" == "index-write" ]]; then
          [[ "$(head -n 1 "${case_dir}/uv.log.index-writes")" == "--if-none-match" ]] ||
            fail "Missing index must use conditional creation"
        fi
      done
    done
  done
}

test_stale_development_overlap() {
  local candidate
  local date
  local boundary
  local case_dir
  local competing
  local expected
  local prior="2.0.0rc3.dev20260802+400"
  local newer="2.0.0rc3.dev20260803+452"

  for date in 20260803 20260804; do
    for boundary in wheel-upload index-write; do
      candidate="2.0.0rc3.dev${date}+451"
      case_dir="${work_dir}/stale-${date}-${boundary}"
      competing="${case_dir}/competing"
      expected="${case_dir}/expected"
      prepare_transaction "$case_dir" "$candidate"
      mkdir -p "$competing"
      ln -s "${case_dir}/r2" "${competing}/r2"
      create_development_wheels "${competing}/dist" "$newer"

      cp -R "${case_dir}/r2" "$expected"
      rm "${expected}/nautilus_trader-${prior}-"*.whl
      cp "${competing}/dist/"*.whl "$expected"
      write_index "$expected"

      (
        export repo_root work_dir
        export -f run_transaction
        MOCK_R2_COMPETING_CASE="$competing" MOCK_R2_COMPETING_BOUNDARY="$boundary" \
          MOCK_R2_COMPETING_VERSION="$newer" MOCK_R2_COMPETING_MATRIX=development \
          run_transaction "$case_dir" "$candidate"
      ) > "${case_dir}/output" 2>&1 || {
        cat "${case_dir}/output" >&2
        fail "Overlapping development publications failed"
      }
      assert_file "${competing}/completed"
      assert_line "${competing}/output" "Wheel publication transaction completed"
      assert_line "${case_dir}/output" \
        "More recent development wheels (20260803+452) already exist; skipping ${candidate}"
      if [[ "$boundary" == "wheel-upload" ]]; then
        assert_absent "${case_dir}/uv.log.index-writes"
        cp "${case_dir}/dist/"*.whl "$expected"
      else
        assert_line "${case_dir}/output" "Index upload failed, rebuilding from R2 before retrying (1/5)"
        [[ "$(cat "${case_dir}/uv.log.index-writes")" == "--if-match" ]] ||
          fail "Superseded publication attempted another conditional write"
      fi
      diff -r "$expected" "${case_dir}/r2" || fail "Stale run changed the newer wheel set or its index"

      run_transaction "$case_dir" "$candidate" > "${case_dir}/retry-output" 2>&1
      assert_line "${case_dir}/retry-output" \
        "More recent development wheels (20260803+452) already exist; skipping ${candidate}"
      diff -r "$expected" "${case_dir}/r2" || fail "Stale retry changed the newer wheel set or its index"
    done
  done
}

test_development_retention_after_conflict() {
  local earlier="2.0.0rc3.dev20260803+451"
  local later="2.0.0rc3.dev20260803+452"
  local case_dir="${work_dir}/development-retention-after-conflict"
  local competitor="${case_dir}/competitor"
  local expected="${case_dir}/expected"
  local output="${case_dir}/output"

  prepare_transaction "$case_dir" "$later"
  mkdir -p "$competitor"
  ln -s "${case_dir}/r2" "${competitor}/r2"
  create_development_wheels "${competitor}/dist" "$earlier"
  cp -R "${case_dir}/r2" "$expected"
  rm "${expected}/nautilus_trader-2.0.0rc3.dev20260802+400-"*.whl
  cp "${case_dir}/dist/"*.whl "$expected"
  write_index "$expected"

  (
    export repo_root work_dir
    export -f run_transaction
    MOCK_R2_COMPETING_CASE="$competitor" MOCK_R2_COMPETING_BOUNDARY=index-write \
      MOCK_R2_COMPETING_VERSION="$earlier" MOCK_R2_COMPETING_MATRIX=development \
      run_transaction "$case_dir" "$later"
  ) > "$output" 2>&1 || {
    cat "$output" >&2
    fail "Newer development publication failed after index conflict"
  }
  assert_line "${competitor}/output" "Wheel publication transaction completed"
  assert_line "$output" "Index upload failed, rebuilding from R2 before retrying (1/5)"
  assert_line "$output" "Wheel publication transaction completed"
  diff -r "$expected" "${case_dir}/r2" || fail "Retry failed to retire the intervening development build"
}

test_partial_publication_retry() {
  local interrupted="2.0.0rc3.dev20260803+452"
  local eligible="2.0.0rc3.dev20260803+451"
  local stable="2.0.0"
  local prior="2.0.0rc3.dev20260802+400"
  local case_dir="${work_dir}/partial-retry"
  local stable_dir="${case_dir}/stable"
  local eligible_dir="${case_dir}/eligible"
  local expected="${case_dir}/expected"
  local orphan="nautilus_trader-${interrupted}-cp313-cp313-manylinux_2_34_x86_64.whl"
  local failed="nautilus_trader-${interrupted}-cp314-cp314-manylinux_2_34_x86_64.whl"
  local remaining="nautilus_trader-${interrupted}-cp315-cp315-manylinux_2_34_x86_64.whl"

  prepare_transaction "$case_dir" "$interrupted"
  mkdir -p "$stable_dir" "$eligible_dir"
  ln -s "${case_dir}/r2" "${stable_dir}/r2"
  ln -s "${case_dir}/r2" "${eligible_dir}/r2"
  create_full_wheels "${stable_dir}/dist" "$stable"
  create_development_wheels "${eligible_dir}/dist" "$eligible"
  cp -R "${case_dir}/r2" "$expected"

  run_expect_failure "${case_dir}/failure" run_transaction "$case_dir" "$interrupted" '' "$failed"
  assert_line "${case_dir}/failure" "Error: Failed to upload ${failed} after 5 attempts"
  cp "${case_dir}/dist/${orphan}" "$expected"
  diff -r "$expected" "${case_dir}/r2" || fail "Interrupted upload changed more than its first wheel"

  run_expect_success "${stable_dir}/output" run_transaction "$stable_dir" "$stable" '' '' stable
  cp "${stable_dir}/dist/"*.whl "$expected"
  rm "${expected}/${orphan}"
  write_index "$expected"
  cp "${case_dir}/dist/${orphan}" "$expected"
  diff -r "$expected" "${case_dir}/r2" || fail "Stable transaction exposed or removed the orphan"

  run_expect_success "${eligible_dir}/output" run_transaction "$eligible_dir" "$eligible"
  assert_line "${eligible_dir}/output" "Wheel publication transaction completed"
  rm "${expected}/nautilus_trader-${prior}-"*.whl "${expected}/${orphan}"
  cp "${eligible_dir}/dist/"*.whl "$expected"
  write_index "$expected"
  cp "${case_dir}/dist/${orphan}" "$expected"
  diff -r "$expected" "${case_dir}/r2" || fail "Partial newer build suppressed or polluted publication"

  rm "${case_dir}/uv.log.wheel-writes"
  run_expect_success "${case_dir}/retry" run_transaction "$case_dir" "$interrupted"
  assert_line "${case_dir}/retry" "R2 object already matches: ${orphan}"
  [[ "$(cat "${case_dir}/uv.log.wheel-writes")" == "${failed}"$'\n'"${remaining}" ]] ||
    fail "Retry must upload only the missing wheels"
  rm "${expected}/nautilus_trader-${eligible}-"*.whl
  cp "${case_dir}/dist/"*.whl "$expected"
  write_index "$expected"
  diff -r "$expected" "${case_dir}/r2" || fail "Retry did not publish the complete verified set"
}

test_competing_wheel_bytes() {
  local version="2.0.0rc3.dev20260803+451"
  local wheel="nautilus_trader-${version}-cp313-cp313-manylinux_2_34_x86_64.whl"
  local mode
  local case_dir
  local output
  local expected

  for mode in matching mismatched; do
    case_dir="${work_dir}/competing-wheel-${mode}"
    expected="${case_dir}/expected"
    output="${case_dir}/output"
    prepare_transaction "$case_dir" "$version"
    cp -R "${case_dir}/r2" "$expected"

    if [[ "$mode" == "matching" ]]; then
      MOCK_R2_COMPETING_WHEEL="$wheel" MOCK_R2_COMPETING_WHEEL_BYTES="$mode" \
        run_expect_success "$output" run_transaction "$case_dir" "$version"
      rm "${expected}/nautilus_trader-2.0.0rc3.dev20260802+400-"*.whl
      cp "${case_dir}/dist/"*.whl "$expected"
      write_index "$expected"
    else
      MOCK_R2_COMPETING_WHEEL="$wheel" MOCK_R2_COMPETING_WHEEL_BYTES="$mode" \
        run_expect_failure "$output" run_transaction "$case_dir" "$version"
      printf 'competing-wheel\n' > "${expected}/${wheel}"
      grep -Fq "Error: Existing R2 object ${wheel} has SHA-256" "$output" ||
        fail "Competing wheel bytes did not fail verification"
      assert_absent "${case_dir}/uv.log.index-writes"
    fi

    diff -r "$expected" "${case_dir}/r2" || fail "Competing wheel changed publication for case ${mode}"
  done
}

test_missing_verified_wheel() {
  local version="2.0.0rc3.dev20260803+451"
  local case_dir="${work_dir}/missing-verified-wheel"
  local wheel="nautilus_trader-${version}-cp314-cp314-manylinux_2_34_x86_64.whl"
  local output="${case_dir}/output"

  prepare_transaction "$case_dir" "$version"
  cp "${case_dir}/r2/index.html" "${case_dir}/original-index"
  MOCK_R2_MISSING_VERIFIED_WHEEL="$wheel" \
    run_expect_failure "$output" run_transaction "$case_dir" "$version"
  assert_absent "${case_dir}/r2/${wheel}"
  assert_line "$output" "Error: R2 is missing verified wheel ${wheel}"
  cmp -s "${case_dir}/original-index" "${case_dir}/r2/index.html" ||
    fail "Missing verified wheel changed the published index"
  assert_absent "${case_dir}/uv.log.index-writes"
}

test_nightly_retention() {
  local version="2.0.0rc3.dev20260803"
  local case_dir="${work_dir}/nightly-retention"
  local expected="${case_dir}/expected"
  local earliest="2.0.0rc3.dev20260801"
  local partial="nautilus_trader-2.0.0rc3.dev20260804-cp313-cp313-manylinux_2_34_x86_64.whl"
  local outdated="nautilus_trader-2.0.0rc3.dev20260731-cp313-cp313-win_amd64.whl"
  local output="${case_dir}/output"

  prepare_transaction "$case_dir" "$version"
  rm "${case_dir}/dist/"*.whl
  create_full_wheels "${case_dir}/dist" "$version"
  create_full_wheels "${case_dir}/r2" "$earliest"
  write_index "${case_dir}/r2"
  cp -R "${case_dir}/r2" "$expected"
  printf 'interrupted-nightly\n' > "${case_dir}/r2/${partial}"
  printf 'failed-nightly-deletion\n' > "${case_dir}/r2/${outdated}"

  NIGHTLY_LOOKBACK=2 run_expect_success "$output" run_transaction "$case_dir" "$version" '' '' nightly
  assert_line "$output" "Wheel publication transaction completed"
  rm "${expected}/nautilus_trader-${earliest}-"*-manylinux_2_34_x86_64.whl
  cp "${case_dir}/dist/"*.whl "$expected"
  write_index "$expected"
  cp "${case_dir}/r2/${partial}" "$expected"
  diff -r "$expected" "${case_dir}/r2" || fail "Nightly publication must retain two distinct dates per platform and preserve other channels"
}

test_nightly_expired_matrix() {
  local before="2.0.0rc3.dev20260802"
  local later="2.0.0rc3.dev20260804"
  local version="2.0.0rc3.dev20260803"
  local case_dir="${work_dir}/expired-nightly"
  local expected="${case_dir}/expected"
  local output="${case_dir}/output"

  mkdir -p "${case_dir}/r2"
  create_full_wheels "${case_dir}/dist" "$version"
  printf 'committed-arm\n' > "${case_dir}/r2/nautilus_trader-${before}-cp313-cp313-macosx_11_0_arm64.whl"
  printf 'committed-x86\n' > "${case_dir}/r2/nautilus_trader-${later}-cp313-cp313-manylinux_2_34_x86_64.whl"
  write_index "${case_dir}/r2"
  cp -R "${case_dir}/r2" "$expected"
  cp "${case_dir}/dist/"*.whl "$expected"

  NIGHTLY_LOOKBACK=1 run_expect_success "$output" run_transaction "$case_dir" "$version" '' '' nightly
  assert_line "$output" "Nightly retention excludes wheels for ${version}; skipping publication"
  assert_absent "${case_dir}/uv.log.index-writes"
  diff -r "$expected" "${case_dir}/r2" || fail "Expired nightly changed its predecessors or was partially indexed"
}

test_index_write_failures() {
  local version="2.0.0rc3.dev20260803+451"
  local case_dir
  local mode
  local output

  for mode in conflict read-error; do
    case_dir="${work_dir}/index-${mode}"
    output="${case_dir}/output"
    prepare_transaction "$case_dir" "$version"
    cp "${case_dir}/r2/index.html" "${case_dir}/original-index.html"
    if [[ "$mode" == "conflict" ]]; then
      MOCK_R2_INDEX_CONFLICT=always \
        run_expect_failure "$output" run_transaction "$case_dir" "$version"
      assert_line "$output" "Error: Failed to upload index after 5 attempts"
      [[ "$(wc -l < "${case_dir}/uv.log.index-writes" | tr -d ' ')" == "5" ]] ||
        fail "Index conflicts must stop after five conditional writes"
    else
      printf 'stale-precondition\n' > "${case_dir}/generated-index.html.etag"
      MOCK_R2_INDEX_READ_ERROR=true \
        run_expect_failure "$output" run_transaction "$case_dir" "$version"
      assert_absent "${case_dir}/uv.log.index-writes"
      assert_absent "${case_dir}/generated-index.html.etag"
    fi
    cmp -s "${case_dir}/original-index.html" "${case_dir}/r2/index.html" ||
      fail "Failed index publication changed the existing index"
    assert_file "${case_dir}/r2/nautilus_trader-2.0.0rc3.dev20260802+400-cp313-cp313-manylinux_2_34_x86_64.whl"
    [[ ! -s "${case_dir}/uv.log" ]] || fail "Failed index publication reached installation validation"
  done
}

test_index_preconditions() {
  local case_dir="${work_dir}/index-preconditions"
  local variable
  local etag
  local output="${case_dir}/output"
  local index_file="${case_dir}/generated-index.html"
  local command_env=(
    env
    "PATH=${work_dir}/r2-bin:$PATH"
    "MOCK_R2_ROOT=${case_dir}/r2"
    "MOCK_UV_LOG=${case_dir}/uv.log"
    CLOUDFLARE_R2_BUCKET_NAME=test-bucket
    CLOUDFLARE_R2_PREFIX=simple/test-nautilus-trader
    CLOUDFLARE_R2_URL=https://r2.invalid
    "PUBLISH_WHEELS_MANIFEST=${case_dir}/manifest"
    "PUBLISH_WHEELS_DELETE_MANIFEST=${case_dir}/delete"
    "PUBLISH_WHEELS_INDEX_FILE=${index_file}"
  )

  prepare_transaction "$case_dir" 2.0.0rc3.dev20260803+451
  : > "${case_dir}/manifest"
  : > "${case_dir}/delete"
  cp "${case_dir}/r2/index.html" "$index_file"
  printf '"initial-etag"\n' > "${index_file}.etag"

  for variable in PUBLISH_WHEELS_MANIFEST PUBLISH_WHEELS_DELETE_MANIFEST; do
    run_expect_failure "$output" "${command_env[@]}" env -u "$variable" \
      bash "${repo_root}/scripts/ci/publish-wheels-r2-upload-index.sh"
    grep -Fq "${variable} is required" "$output" || fail "Missing ${variable} was not rejected"
  done
  for etag in '' None; do
    printf '%s\n' "$etag" > "${index_file}.etag"
    run_expect_failure "$output" "${command_env[@]}" \
      bash "${repo_root}/scripts/ci/publish-wheels-r2-upload-index.sh"
    assert_line "$output" "Error: Generated index is missing its write precondition"
  done
  for etag in '' None '*'; do
    run_expect_failure "$output" "${command_env[@]}" "MOCK_R2_INDEX_ETAG=$etag" \
      bash "${repo_root}/scripts/ci/publish-wheels-generate-index.sh"
    assert_line "$output" "Error: R2 index response is missing an ETag"
    assert_absent "${index_file}.etag"
  done
  assert_absent "${case_dir}/uv.log.index-writes"
  cmp -s "$index_file" "${case_dir}/r2/index.html" ||
    fail "Invalid index preconditions changed the existing index"
}

test_stable_retention() {
  local version="2.0.0"
  local case_dir="${work_dir}/stable-retention"
  local expected="${case_dir}/expected"
  local output="${case_dir}/output"

  mkdir -p "${case_dir}/r2"
  create_full_wheels "${case_dir}/dist" "$version"
  printf 'older-release\n' > \
    "${case_dir}/r2/nautilus_trader-1.231.0-cp313-cp313-manylinux_2_34_x86_64.whl"
  printf 'development\n' > \
    "${case_dir}/r2/nautilus_trader-2.0.0rc3.dev20260803+451-cp313-cp313-manylinux_2_34_x86_64.whl"
  printf 'first-nightly\n' > \
    "${case_dir}/r2/nautilus_trader-2.0.0rc3.dev20260801-cp313-cp313-manylinux_2_34_x86_64.whl"
  printf 'second-nightly\n' > \
    "${case_dir}/r2/nautilus_trader-2.0.0rc3.dev20260802-cp313-cp313-manylinux_2_34_x86_64.whl"
  write_index "${case_dir}/r2"
  cp -R "${case_dir}/r2" "$expected"
  cp "${case_dir}/dist/"*.whl "$expected"
  write_index "$expected"

  NIGHTLY_LOOKBACK=1 run_expect_success "$output" run_transaction "$case_dir" "$version" '' '' stable
  diff -r "$expected" "${case_dir}/r2" || fail "Stable publication changed previously published wheels"
  [[ ! -s "${case_dir}/delete" ]] || fail "Stable publication selected wheels for deletion"
}

test_orphan_purge_index_order() {
  local case_dir="${work_dir}/orphan-purge"
  local mock_bin="${work_dir}/r2-bin"
  local orphan="nautilus_trader-1.221.0.dev20251026+11610-cp311-cp311-macosx_15_0_arm64.whl"
  local output="${case_dir}/output"
  local prefix="simple/test-nautilus-trader"
  local status

  mkdir -p "${case_dir}/r2"
  printf 'orphan\n' > "${case_dir}/r2/${orphan}"
  printf 'release\n' > "${case_dir}/r2/nautilus_trader-2.0.0-cp313-cp313-manylinux_2_34_x86_64.whl"
  write_index "${case_dir}/r2"

  set +e
  env \
    PATH="${mock_bin}:$PATH" \
    AWS_ACCESS_KEY_ID=mock \
    AWS_SECRET_ACCESS_KEY=mock \
    MOCK_R2_ROOT="${case_dir}/r2" \
    MOCK_UV_LOG="${case_dir}/uv.log" \
    MOCK_R2_FAIL_DELETE="$orphan" \
    CLOUDFLARE_R2_BUCKET_NAME=test-bucket \
    CLOUDFLARE_R2_PREFIX="$prefix" \
    CLOUDFLARE_R2_URL=https://r2.invalid \
    REPO_ROOT="$repo_root" \
    bash "${repo_root}/scripts/purge-orphan-dev-wheels.sh" --apply > "$output" 2>&1
  status=$?
  set -e

  if [[ "$status" -ne 94 ]]; then
    cat "$output" >&2
    fail "Orphan purge returned status ${status}, expected delete failure status 94"
  fi

  assert_file "${case_dir}/r2/${orphan}"
  if grep -Fq "$orphan" "${case_dir}/r2/index.html"; then
    fail "Failed orphan deletion left a stale index link"
  fi
}

test_publication_transaction() {
  local version="2.0.0rc3.dev20260803+451"
  local success="${work_dir}/transaction-success"
  local failure="${work_dir}/transaction-failure"
  local upload_failure="${work_dir}/transaction-upload-failure"
  local stale="${work_dir}/transaction-stale"
  local mismatch="${work_dir}/transaction-mismatch"
  local extra="${work_dir}/transaction-extra"
  local old="nautilus_trader-2.0.0rc3.dev20260802+400-cp313-cp313-manylinux_2_34_x86_64.whl"
  local output="${work_dir}/transaction-output"

  prepare_transaction "$success" "$version"
  run_transaction "$success" "$version"
  assert_absent "${success}/r2/${old}"
  assert_file "${success}/r2/nautilus_trader-2.0.0rc3-cp313-cp313-manylinux_2_34_x86_64.whl"
  assert_file "${success}/r2/nautilus_trader-2.0.0rc3.dev20260802-cp313-cp313-manylinux_2_34_x86_64.whl"
  assert_file "${success}/r2/nautilus_trader-2.0.0a20260802-cp313-cp313-manylinux_2_34_x86_64.whl"
  assert_file "${success}/r2/other-object.txt"
  cmp -s "${success}/generated-index.html" "${success}/r2/index.html" ||
    fail "Published index did not match generated index"
  grep -Fq "nautilus-trader==${version}" "${success}/uv.log" ||
    fail "Public-index install did not pin the publication version"

  prepare_transaction "$failure" "$version"
  run_expect_failure "$output" run_transaction "$failure" "$version" "$old"
  assert_file "${failure}/r2/${old}"
  if grep -Fq "$old" "${failure}/r2/index.html"; then
    fail "Failed deletion left a stale index link"
  fi
  cmp -s "${failure}/generated-index.html" "${failure}/r2/index.html" ||
    fail "Failed deletion changed the verified index"

  prepare_transaction "$upload_failure" "$version"
  cp "${upload_failure}/r2/index.html" "${upload_failure}/original-index.html"
  failed_upload="nautilus_trader-${version}-cp314-cp314-manylinux_2_34_x86_64.whl"
  run_expect_failure "$output" run_transaction "$upload_failure" "$version" '' "$failed_upload"
  cmp -s "${upload_failure}/original-index.html" "${upload_failure}/r2/index.html" ||
    fail "Partial upload changed the old index"
  assert_file "${upload_failure}/r2/nautilus_trader-${version}-cp313-cp313-manylinux_2_34_x86_64.whl"
  assert_absent "${upload_failure}/r2/${failed_upload}"
  assert_file "${upload_failure}/r2/${old}"

  prepare_transaction "$stale" "$version"
  printf 'newer-development\n' > \
    "${stale}/r2/nautilus_trader-2.0.0rc3.dev20260803+452-cp313-cp313-manylinux_2_34_x86_64.whl"
  write_index "${stale}/r2"
  cp "${stale}/r2/index.html" "${stale}/original-index.html"
  run_transaction "$stale" "$version" > "$output" 2>&1
  assert_line "$output" \
    "More recent development wheels (20260803+452) already exist; skipping ${version}"
  cmp -s "${stale}/original-index.html" "${stale}/r2/index.html" ||
    fail "Stale publication changed the index"
  assert_file "${stale}/r2/${old}"
  if [[ -s "${stale}/uv.log" ]]; then
    fail "Stale publication ran public-index verification"
  fi
  for python_tag in cp313 cp314 cp315; do
    assert_absent \
      "${stale}/r2/nautilus_trader-${version}-${python_tag}-${python_tag}-manylinux_2_34_x86_64.whl"
  done

  prepare_transaction "$mismatch" "$version"
  printf 'wrong-current-bytes\n' > \
    "${mismatch}/r2/nautilus_trader-${version}-cp313-cp313-manylinux_2_34_x86_64.whl"
  write_index "${mismatch}/r2"
  cp "${mismatch}/r2/index.html" "${mismatch}/original-index.html"
  run_expect_failure "$output" run_transaction "$mismatch" "$version"
  cmp -s "${mismatch}/original-index.html" "${mismatch}/r2/index.html" ||
    fail "Mismatched existing object changed the index"
  mismatched_bytes="$(cat \
    "${mismatch}/r2/nautilus_trader-${version}-cp313-cp313-manylinux_2_34_x86_64.whl")"
  if [[ "$mismatched_bytes" != "wrong-current-bytes" ]]; then
    fail "Mismatched existing object was overwritten"
  fi

  prepare_transaction "$extra" "$version"
  printf 'unexpected-current-target\n' > \
    "${extra}/r2/nautilus_trader-${version}-cp311-cp311-manylinux_2_34_x86_64.whl"
  write_index "${extra}/r2"
  cp "${extra}/r2/index.html" "${extra}/original-index.html"
  run_expect_failure "$output" run_transaction "$extra" "$version"
  cmp -s "${extra}/original-index.html" "${extra}/r2/index.html" ||
    fail "Unexpected current-version object changed the index"
  assert_absent "${extra}/r2/nautilus_trader-${version}-cp313-cp313-manylinux_2_34_x86_64.whl"
}

test_public_verification_failures() {
  local version="2.0.0rc3.dev20260803+451"
  local case_dir
  local mode
  local output
  local status
  local old="nautilus_trader-2.0.0rc3.dev20260802+400-cp313-cp313-manylinux_2_34_x86_64.whl"

  for mode in once always install; do
    case_dir="${work_dir}/public-verification-${mode}"
    output="${case_dir}/output"
    prepare_transaction "$case_dir" "$version"
    if [[ "$mode" == "once" ]]; then
      MOCK_CURL_TIMEOUT=once \
        run_expect_success "$output" run_transaction "$case_dir" "$version"
      [[ "$(wc -l < "${case_dir}/uv.log.curl" | tr -d ' ')" == "2" ]] ||
        fail "Public index timeout must recover on the second request"
      assert_line "${case_dir}/uv.log.sleep" "2"
      assert_absent "${case_dir}/r2/${old}"
    elif [[ "$mode" == "always" ]]; then
      MOCK_CURL_TIMEOUT=always \
        run_expect_failure "$output" run_transaction "$case_dir" "$version"
      [[ "$(wc -l < "${case_dir}/uv.log.curl" | tr -d ' ')" == "5" ]] ||
        fail "Public index timeout must stop after five requests"
      [[ "$(cat "${case_dir}/uv.log.sleep")" == $'2\n4\n8\n16' ]] ||
        fail "Public index retries must use exponential backoff"
      [[ ! -s "${case_dir}/uv.log" ]] || fail "Public index failure reached installation validation"
      assert_file "${case_dir}/r2/${old}"
    else
      if MOCK_UV_INSTALL_FAIL=true run_transaction "$case_dir" "$version" > "$output" 2>&1; then
        status=0
      else
        status=$?
      fi
      [[ "$status" == "100" ]] || fail "Installation failure returned ${status}, expected 100"
      [[ "$(wc -l < "${case_dir}/uv.log.curl" | tr -d ' ')" == "1" ]] ||
        fail "Installation failure must follow one successful index request"
      [[ "$(wc -l < "${case_dir}/uv.log" | tr -d ' ')" == "2" ]] ||
        fail "Installation must run once after creating its environment"
      assert_file "${case_dir}/r2/${old}"
    fi
  done
}

create_r2_mocks "${work_dir}/r2-bin"

test_policy_and_version
test_security_gate
test_nightly_security_gate
test_release_security_gate
test_sha256_portability
test_artifact_matrix
test_stable_retention
test_publication_transaction
test_public_verification_failures
test_overlapping_publication
test_stale_development_overlap
test_development_retention_after_conflict
test_partial_publication_retry
test_competing_wheel_bytes
test_missing_verified_wheel
test_nightly_retention
test_nightly_expired_matrix
test_index_write_failures
test_index_preconditions
test_orphan_purge_index_order

echo "Wheel publishing tests passed"
