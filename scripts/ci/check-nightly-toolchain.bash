#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
TOOLS_TOML="${REPO_ROOT}/tools.toml"
CARGO_TOML="${REPO_ROOT}/Cargo.toml"

case "$#:${1:-}:${2:-}" in
  1:miri: | 2:miri:--verify-installed | 2:docsrs:?*) ;;
  *)
    echo "Usage: $0 miri [--verify-installed] | docsrs <toolchain>" >&2
    exit 2
    ;;
esac

read_version() {
  local path="$1" section="$2" key="$3"

  awk -v header="[$section]" -v key="$key" -v quote="[\"']" '
    BEGIN { FS = quote }
    { sub(/^[[:space:]]*/, "") }
    index($0, header) == 1 { in_section=1; next }
    /^\[/ { in_section=0 }
    in_section && $0 ~ "^" key "[[:space:]]*=[[:space:]]*" quote {
      print $2
      exit
    }
  ' "$path"
}
validate_rustc_version() {
  local label="$1"
  local version="$2"

  if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Error: ${label} must be a numeric major.minor.patch version, was '${version}'" >&2
    exit 1
  fi
}

validate_cargo_rust_version() {
  local version="$1"

  if [[ ! "$version" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]]; then
    echo "Error: Cargo.toml [workspace.package].rust-version must have one to three numeric components, was '${version}'" >&2
    exit 1
  fi
}

version_is_at_least() {
  local candidate_major candidate_minor candidate_patch
  local required_major required_minor required_patch

  IFS=. read -r candidate_major candidate_minor candidate_patch <<< "$1"
  IFS=. read -r required_major required_minor required_patch <<< "$2"
  candidate_minor="${candidate_minor:-0}"
  candidate_patch="${candidate_patch:-0}"
  required_minor="${required_minor:-0}"
  required_patch="${required_patch:-0}"

  if ((candidate_major != required_major)); then
    ((candidate_major > required_major))
  elif ((candidate_minor != required_minor)); then
    ((candidate_minor > required_minor))
  else
    ((candidate_patch >= required_patch))
  fi
}

read_installed_rustc_version() {
  local rustc_output installed_version

  if ! rustc_output="$("$@")"; then
    echo "Error: Could not run rustc for ${toolchain}" >&2
    exit 1
  fi

  installed_version="$(printf '%s\n' "$rustc_output" | awk '{print $2; exit}')"
  installed_version="${installed_version%%-*}"
  validate_rustc_version "installed ${toolchain} rustc version" "$installed_version"
  printf '%s\n' "$installed_version"
}

workspace_rust_version="$(read_version "$CARGO_TOML" workspace.package rust-version)"
validate_cargo_rust_version "$workspace_rust_version"

if [[ "$1" == miri ]]; then
  label=Miri
  section=miri
  toolchain="$(bash "${REPO_ROOT}/scripts/tool-version.sh" miri)"
  rustc_version="$(read_version "$TOOLS_TOML" miri rustc-version)"
  validate_rustc_version "tools.toml [miri].rustc-version" "$rustc_version"
else
  label=docs.rs
  section=nightly
  toolchain="$2"
  # Ask Cargo to select the compiler and print its version without compiling
  rustc_version="$(read_installed_rustc_version cargo +"${toolchain}" -Z unstable-options \
    rustc --offline --locked --manifest-path "${REPO_ROOT}/crates/Cargo.toml" --lib --print=cfg -- --version)"
fi

if ! version_is_at_least "$rustc_version" "$workspace_rust_version"; then
  printf 'Error: %s %s uses rustc %s, below workspace rust-version %s\n' \
    "$label" "$toolchain" "$rustc_version" "$workspace_rust_version" >&2
  printf '       Update tools.toml [%s] to a compatible %s nightly.\n' "$section" "$label" >&2
  exit 1
fi

if [[ "$1" == miri && "${2:-}" == --verify-installed ]]; then
  installed_rustc_version="$(read_installed_rustc_version rustc +"${toolchain}" --version)"
  if [[ "$installed_rustc_version" != "$rustc_version" ]]; then
    printf 'Error: %s provides rustc %s, expected %s from tools.toml [miri]\n' \
      "$toolchain" "$installed_rustc_version" "$rustc_version" >&2
    exit 1
  fi
fi

printf 'Verified %s rustc %s supports workspace Rust %s\n' \
  "$toolchain" "$rustc_version" "$workspace_rust_version"
