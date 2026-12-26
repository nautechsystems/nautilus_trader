#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT
export PUBLISH_WHEELS_SKIP_FILE="${work_dir}/skip"
index_file="${PUBLISH_WHEELS_INDEX_FILE:?PUBLISH_WHEELS_INDEX_FILE is required}"
rm -f "${index_file}.etag"

bash "${script_dir}/publish-wheels-r2-upload-new-wheels.sh"
if [[ -e "$PUBLISH_WHEELS_SKIP_FILE" ]]; then
  exit 0
fi
bash "${script_dir}/publish-wheels-r2-upload-index.sh" --plan-retention
if [[ -e "$PUBLISH_WHEELS_SKIP_FILE" ]]; then
  exit 0
fi
bash "${script_dir}/publish-wheels-r2-verify-files.sh"
bash "${script_dir}/publish-wheels-r2-remove-old-wheels.sh" apply

echo "Wheel publication transaction completed"
