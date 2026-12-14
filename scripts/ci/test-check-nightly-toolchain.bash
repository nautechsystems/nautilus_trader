#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
CHECK_SCRIPT="${SCRIPT_DIR}/check-nightly-toolchain.bash"

bash "$CHECK_SCRIPT" miri

test_root="$(mktemp -d)"
trap 'rm -rf "$test_root"' EXIT

mkdir -p "${test_root}/scripts/ci"
cp "$CHECK_SCRIPT" "${test_root}/scripts/ci/check-nightly-toolchain.bash"
cp "${REPO_ROOT}/scripts/tool-version.sh" "${test_root}/scripts/tool-version.sh"
test_check_script="${test_root}/scripts/ci/check-nightly-toolchain.bash"

write_versions() {
  local miri_rustc_version="$1"
  local workspace_rust_version="$2"

  printf '[miri]\nversion = "nightly-2026-07-14"\nrustc-version = "%s"\n' \
    "$miri_rustc_version" > "${test_root}/tools.toml"
  printf '[workspace.package]\nrust-version = "%s"\n' \
    "$workspace_rust_version" > "${test_root}/Cargo.toml"
}

expect_success() {
  local miri_rustc_version="$1"
  local workspace_rust_version="$2"

  write_versions "$miri_rustc_version" "$workspace_rust_version"
  if ! bash "$test_check_script" miri > "${test_root}/output" 2>&1; then
    echo "Expected Miri rustc ${miri_rustc_version} to support workspace Rust ${workspace_rust_version}" >&2
    cat "${test_root}/output" >&2
    exit 1
  fi
}

expect_failure() {
  local miri_rustc_version="$1"
  local workspace_rust_version="$2"

  write_versions "$miri_rustc_version" "$workspace_rust_version"
  if bash "$test_check_script" miri > "${test_root}/output" 2>&1; then
    echo "Expected Miri rustc ${miri_rustc_version} to reject workspace Rust ${workspace_rust_version}" >&2
    exit 1
  fi

  grep -Fq "below workspace rust-version" "${test_root}/output"
}

expect_success "1.99.0" "1.99.0"
expect_success "1.99.0" "1.97.1"
expect_success "1.99.0" "1.97"
expect_success "1.99.0" "1"
expect_failure "1.99.0" "1.99.1"
expect_failure "1.99.0" "1.100.0"
expect_failure "1.99.0" "2"

fake_bin="${test_root}/bin"
mkdir -p "$fake_bin"
cat > "${fake_bin}/rustc" << 'EOF'
#!/usr/bin/env bash
[[ $# -eq 2 && "$1" == "+${TEST_TOOLCHAIN}" && "$2" == --version ]] || exit 1
echo "rustup warning" >&2
echo "rustc ${TEST_RUSTC_VERSION}-nightly (test 2026-07-14)"
EOF
chmod +x "${fake_bin}/rustc"

write_versions "1.99.0" "1.97.1"
PATH="${fake_bin}:${PATH}" TEST_TOOLCHAIN=nightly-2026-07-14 TEST_RUSTC_VERSION=1.99.0 \
  bash "$test_check_script" miri --verify-installed > "${test_root}/output" 2>&1

write_versions "1.98.0" "1.97.1"
if PATH="${fake_bin}:${PATH}" TEST_TOOLCHAIN=nightly-2026-07-14 TEST_RUSTC_VERSION=1.99.0 \
  bash "$test_check_script" miri --verify-installed > "${test_root}/output" 2>&1; then
  echo "Expected installed rustc mismatch to fail" >&2
  exit 1
fi
grep -Fq "provides rustc 1.99.0, expected 1.98.0" "${test_root}/output"

cat > "${fake_bin}/cargo" << 'EOF'
#!/usr/bin/env bash
[[ "$1" == "+${TEST_TOOLCHAIN}" && "$4" == rustc && "${*: -3}" == '--print=cfg -- --version' ]] || exit 1
echo "rustc ${TEST_CARGO_RUSTC_VERSION}-nightly (test)"
EOF
chmod +x "${fake_bin}/cargo"

printf '%s\n' '[workspace.package]' 'rust-version = "1.100.1" # previously rust-version = "1.100.0"' \
  > "${test_root}/Cargo.toml"
if PATH="${fake_bin}:${PATH}" TEST_TOOLCHAIN=nightly-2026-11-07 TEST_CARGO_RUSTC_VERSION=1.100.0 \
  bash "$test_check_script" docsrs nightly-2026-11-07 > "${test_root}/output" 2>&1; then
  echo "Expected the docs.rs check to reject Cargo's rustc 1.100.0 with workspace Rust 1.100.1" >&2
  exit 1
fi
grep -Fq 'docs.rs nightly-2026-11-07 uses rustc 1.100.0, below workspace rust-version 1.100.1' \
  "${test_root}/output"

printf '%s\n' '[workspace.package]' "rust-version = '1.100.1' # previously rust-version = \"1.100.0\"" \
  > "${test_root}/Cargo.toml"
PATH="${fake_bin}:${PATH}" TEST_TOOLCHAIN=nightly-2026-11-07 TEST_CARGO_RUSTC_VERSION=1.101.0 \
  bash "$test_check_script" docsrs nightly-2026-11-07 > "${test_root}/output" 2>&1
grep -Fxq 'Verified nightly-2026-11-07 rustc 1.101.0 supports workspace Rust 1.100.1' \
  "${test_root}/output"

echo "Nightly toolchain check tests passed"
