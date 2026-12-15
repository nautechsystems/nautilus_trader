#!/usr/bin/env bash
set -euo pipefail

if [[ ! ($# -eq 1 && "$1" == "apply") && ! ($# -eq 3 && "$1" == "plan") ]]; then
  echo "Usage: $0 apply | plan <remote-files> <available-files>" >&2
  exit 1
fi

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/ci/publish-wheels-r2-index.bash
source "${script_dir}/publish-wheels-r2-index.bash"

delete_manifest="${PUBLISH_WHEELS_DELETE_MANIFEST:?PUBLISH_WHEELS_DELETE_MANIFEST is required}"
version="${PUBLISH_WHEEL_VERSION:?PUBLISH_WHEEL_VERSION is required}"
matrix="${PUBLISH_WHEEL_MATRIX:?PUBLISH_WHEEL_MATRIX is required}"
bucket="${CLOUDFLARE_R2_BUCKET_NAME:?CLOUDFLARE_R2_BUCKET_NAME is required}"
prefix="${CLOUDFLARE_R2_PREFIX:?CLOUDFLARE_R2_PREFIX is required}"
endpoint="${CLOUDFLARE_R2_URL:?CLOUDFLARE_R2_URL is required}"
bucket_path="s3://${bucket}/${prefix}/"

apply_deletions() {
  local filename
  local success
  local attempt

  if [[ ! -s "$delete_manifest" ]]; then
    echo "No old wheels selected for deletion"
    return
  fi

  while IFS= read -r filename; do
    if ! [[ "$filename" =~ ^nautilus_trader-[A-Za-z0-9_.+]+-[A-Za-z0-9_.-]+\.whl$ ]]; then
      echo "Error: Refusing unsafe wheel deletion target ${filename}" >&2
      exit 1
    fi

    success=false
    attempt=1
    while [[ "$attempt" -le 5 ]]; do
      if aws s3 rm "${bucket_path}${filename}" --endpoint-url="$endpoint" \
        --cli-connect-timeout 10 --cli-read-timeout 60; then
        success=true
        break
      fi

      if [[ "$attempt" -lt 5 ]]; then
        echo "Delete failed for ${filename}, retrying (${attempt}/5)"
        sleep $((2 ** attempt))
      fi
      attempt=$((attempt + 1))
    done

    if [[ "$success" != "true" ]]; then
      echo "Error: Failed to delete ${filename} after 5 attempts" >&2
      exit 1
    fi
    echo "Deleted old wheel ${filename}"
  done < "$delete_manifest"
}

if [[ "$1" == "apply" ]]; then
  apply_deletions
  exit 0
fi

work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT
remote_files=$2
available_files=$3
planned="${work_dir}/planned"
: > "$planned"

nightly_wheels() {
  local filename

  while IFS= read -r filename; do
    if [[ "$filename" =~ ^nautilus_trader-.*(a|\.dev)([0-9]{8})-cp[0-9]+-cp[0-9]+-([A-Za-z0-9_.]+)\.whl$ ]]; then
      printf '%s\t%s\t%s\n' "${BASH_REMATCH[3]}" "${BASH_REMATCH[2]}" "$filename"
    fi
  done < "$1"
}

if [[ "$matrix" == "development" ]]; then
  while IFS= read -r filename; do
    remote="${filename#nautilus_trader-}"
    remote="${remote%%-*}"
    if [[ "$filename" == nautilus_trader-*.whl ]] &&
      development_version_precedes "$remote" "$version"; then
      echo "$filename" >> "$planned"
    fi
  done < "$remote_files"
elif [[ "$matrix" == "nightly" ]]; then
  lookback="${NIGHTLY_LOOKBACK:-30}"
  if ! [[ "$lookback" =~ ^[1-9][0-9]*$ ]]; then
    echo "Error: NIGHTLY_LOOKBACK must be a positive integer" >&2
    exit 1
  fi

  cutoffs="${work_dir}/cutoffs"
  nightly_wheels "$available_files" | sort -u -k1,1 -k2,2nr |
    awk -F '\t' -v lookback="$lookback" '++count[$1] == lookback {
      print $1 "\t" $2
    }' > "$cutoffs"

  nightly_wheels "$remote_files" |
    awk -F '\t' 'FILENAME == ARGV[1] { cutoff[$1] = $2; next }
      ($1 in cutoff) && $2 < cutoff[$1] { print $3 }' "$cutoffs" - > "$planned"
elif [[ "$matrix" != "stable" ]]; then
  echo "Error: Unknown wheel matrix ${matrix}" >&2
  exit 1
fi

sort -u "$planned" > "$delete_manifest"
echo "Planned $(wc -l < "$delete_manifest" | tr -d ' ') old wheel deletions"
