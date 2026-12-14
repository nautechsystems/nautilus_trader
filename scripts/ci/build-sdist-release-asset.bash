#!/usr/bin/env bash
# Build the source distribution and export its release asset path
set -euo pipefail

dist_dir="${1:-./dist}"

if ! command -v uv > /dev/null; then
  echo "::error::uv not found."
  exit 1
fi
if ! command -v git > /dev/null; then
  echo "::error::git not found."
  exit 1
fi
if ! command -v tar > /dev/null; then
  echo "::error::tar not found."
  exit 1
fi

mkdir -p "$dist_dir"
build_root="$(mktemp -d)"
target_entries="$(mktemp)"
trap 'rm -rf "$build_root" "$target_entries"' EXIT

# Archive tracked files to keep local Rust target directories out of the sdist
git archive --format=tar HEAD | tar -xf - -C "$build_root"
bash "$build_root/scripts/package-version.sh" --check > /dev/null
(
  cd "$build_root/python"
  uv build --sdist --out-dir "$build_root/dist"
)

archives=("$build_root"/dist/*.tar.gz)
if [[ ${#archives[@]} -ne 1 || ! -f "${archives[0]}" ]]; then
  echo "::error::Expected one source distribution from Maturin."
  exit 1
fi
archive="${archives[0]}"

if tar -tzf "$archive" | grep '/target/' > "$target_entries"; then
  echo "::error::sdist contains Rust target artifacts:"
  head -n 20 "$target_entries"
  exit 1
fi

asset_name="$(basename "$archive")"
sdist_root="${asset_name%.tar.gz}"
mkdir "$build_root/sdist"
tar -xzf "$archive" -C "$build_root/sdist"
sdist="$build_root/sdist/$sdist_root"

# Maturin trims the workspace but copies its lockfile unchanged. Resolve the
# packaged workspace after removing the override for the omitted internal crate.
(
  cd "$sdist"
  sed '/^\[patch\.crates-io\]/,/^\[/ {
    /^# Use the in-tree binding metadata and its matching derive macros for workspace builds\.$/d
    /^pyo3-stub-gen = { path = /d
  }' Cargo.toml > Cargo.toml.sdist
  mv Cargo.toml.sdist Cargo.toml
  cargo update --workspace
)

# Retain Maturin's archive order and metadata for reproducible release assets
python3 - "$archive" "$sdist" "$build_root/$asset_name" << 'PY'
import gzip
import sys
import tarfile
from pathlib import Path

archive, sdist, output = map(Path, sys.argv[1:])
manifests = {f"{sdist.name}/{name}": sdist / name for name in ("Cargo.toml", "Cargo.lock")}

with (
    tarfile.open(archive, "r:gz") as source,
    output.open("wb") as compressed,
    gzip.GzipFile(fileobj=compressed, filename="", mode="wb", mtime=0) as stream,
    tarfile.open(fileobj=stream, mode="w|") as destination,
):
    for member in source:
        replacement = manifests.get(member.name)
        if replacement is None:
            destination.addfile(member, source.extractfile(member))
        else:
            member.size = replacement.stat().st_size
            with replacement.open("rb") as contents:
                destination.addfile(member, contents)
PY

asset_path="$dist_dir/$asset_name"
mv "$build_root/$asset_name" "$asset_path"
echo "Built sdist: $asset_path"

if [[ -n "${GITHUB_ENV:-}" ]]; then
  {
    printf 'ASSET_PATH=%s\n' "$asset_path"
    printf 'ASSET_NAME=%s\n' "$asset_name"
  } >> "$GITHUB_ENV"
fi
