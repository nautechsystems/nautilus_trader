#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

# shellcheck source=scripts/ci/publish-wheels-r2-index.bash
source "${script_dir}/publish-wheels-r2-index.bash"

manifest="${PUBLISH_WHEELS_MANIFEST:?PUBLISH_WHEELS_MANIFEST is required}"
version="${PUBLISH_WHEEL_VERSION:?PUBLISH_WHEEL_VERSION is required}"
matrix="${PUBLISH_WHEEL_MATRIX:?PUBLISH_WHEEL_MATRIX is required}"
bucket="${CLOUDFLARE_R2_BUCKET_NAME:?CLOUDFLARE_R2_BUCKET_NAME is required}"
prefix="${CLOUDFLARE_R2_PREFIX:?CLOUDFLARE_R2_PREFIX is required}"
endpoint="${CLOUDFLARE_R2_URL:?CLOUDFLARE_R2_URL is required}"
skip_file="${PUBLISH_WHEELS_SKIP_FILE:?PUBLISH_WHEELS_SKIP_FILE is required}"
bucket_path="s3://${bucket}/${prefix}/"

if [[ ! -s "$manifest" ]]; then
  echo "Error: Wheel manifest is empty or missing" >&2
  exit 1
fi

work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT
listing="${work_dir}/listing"
remote_files="${work_dir}/remote-files"

manifest_object() {
  awk -F '\t' -v filename="$1" '$3 == filename { print $1, $2 }' "$manifest"
}

verify_remote() {
  local filename=$1
  local expected_hash=$2
  local expected_size=$3
  local destination="${work_dir}/${filename}"
  local actual_hash
  local actual_size

  aws s3 cp "${bucket_path}${filename}" "$destination" \
    --endpoint-url="$endpoint" --no-progress \
    --cli-connect-timeout 10 --cli-read-timeout 60
  actual_hash="$(bash "${script_dir}/publish-wheels-sha256.bash" "$destination")"
  if [[ "$actual_hash" != "$expected_hash" ]]; then
    echo "Error: Existing R2 object ${filename} has SHA-256 ${actual_hash}, expected ${expected_hash}" >&2
    exit 1
  fi
  actual_size="$(wc -c < "$destination" | tr -d ' ')"
  if [[ "$actual_size" != "$expected_size" ]]; then
    echo "Error: Existing R2 object ${filename} has size ${actual_size}, expected ${expected_size}" >&2
    exit 1
  fi
}

if [[ "$matrix" == "development" ]]; then
  if ! [[ "$version" =~ $development_version_pattern ]]; then
    echo "Error: Invalid development version ${version}" >&2
    exit 1
  fi

  read_index "${work_dir}/index.html" "$bucket" "$prefix" "$endpoint" > /dev/null
  index_hashes "${work_dir}/index.html" | cut -f1 > "${work_dir}/published-files"
  if development_superseded "$version" "${work_dir}/published-files"; then
    : > "$skip_file"
    exit 0
  fi
fi

aws s3 ls "$bucket_path" --endpoint-url="$endpoint" \
  --cli-connect-timeout 10 --cli-read-timeout 60 > "$listing"
awk 'NF >= 4 { print $4 }' "$listing" | sort -u > "$remote_files"

current_prefix="nautilus_trader-${version}-"
while IFS= read -r filename; do
  if [[ "$filename" == "${current_prefix}"*.whl ]]; then
    expected="$(manifest_object "$filename")"
    if [[ -z "$expected" ]]; then
      echo "Error: R2 contains unexpected wheel for current version: ${filename}" >&2
      exit 1
    fi
    read -r expected_hash expected_size <<< "$expected"
    verify_remote "$filename" "$expected_hash" "$expected_size"
  fi
done < "$remote_files"

while IFS=$'\t' read -r expected_hash expected_size filename; do
  if grep -Fxq "$filename" "$remote_files"; then
    echo "R2 object already matches: ${filename}"
    continue
  fi

  source="dist/${filename}"
  success=false
  attempt=1
  while [[ "$attempt" -le 5 ]]; do
    if aws s3api put-object --bucket "$bucket" --key "${prefix}/${filename}" \
      --body "$source" --if-none-match '*' --endpoint-url="$endpoint" \
      --content-type "application/zip" --cli-connect-timeout 10 --cli-read-timeout 60 \
      2> "${work_dir}/upload-error" ||
      grep -Eq '\((PreconditionFailed|412)\)' "${work_dir}/upload-error"; then
      success=true
      break
    fi
    cat "${work_dir}/upload-error" >&2

    if [[ "$attempt" -lt 5 ]]; then
      echo "Upload failed for ${filename}, retrying (${attempt}/5)"
      sleep $((2 ** attempt))
    fi
    attempt=$((attempt + 1))
  done

  if [[ "$success" != "true" ]]; then
    echo "Error: Failed to upload ${filename} after 5 attempts" >&2
    exit 1
  fi

  verify_remote "$filename" "$expected_hash" "$expected_size"
  echo "Uploaded and verified ${filename}"
done < "$manifest"
