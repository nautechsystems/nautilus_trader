#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/ci/publish-wheels-r2-index.bash
source "${script_dir}/publish-wheels-r2-index.bash"

manifest="${PUBLISH_WHEELS_MANIFEST:?PUBLISH_WHEELS_MANIFEST is required}"
delete_manifest="${PUBLISH_WHEELS_DELETE_MANIFEST:?PUBLISH_WHEELS_DELETE_MANIFEST is required}"
index_file="${PUBLISH_WHEELS_INDEX_FILE:?PUBLISH_WHEELS_INDEX_FILE is required}"
bucket="${CLOUDFLARE_R2_BUCKET_NAME:?CLOUDFLARE_R2_BUCKET_NAME is required}"
prefix="${CLOUDFLARE_R2_PREFIX:?CLOUDFLARE_R2_PREFIX is required}"
endpoint="${CLOUDFLARE_R2_URL:?CLOUDFLARE_R2_URL is required}"
bucket_path="s3://${bucket}/${prefix}/"

work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT
existing_index="${work_dir}/index.html"
published="${work_dir}/published"
remote_files="${work_dir}/remote-files"
hashes="${work_dir}/hashes"
etag_file="${index_file}.etag"
rm -f "$etag_file"

# Capture the ETag before listing wheels so a concurrent index write invalidates this snapshot
etag="$(read_index "$existing_index" "$bucket" "$prefix" "$endpoint")"
index_hashes "$existing_index" > "$published"

current_prefix=
plan_retention=${1:-}
if [[ "$plan_retention" == "--plan-retention" ]]; then
  version="${PUBLISH_WHEEL_VERSION:?PUBLISH_WHEEL_VERSION is required}"
  current_prefix="nautilus_trader-${version}-"
  matrix="${PUBLISH_WHEEL_MATRIX:?PUBLISH_WHEEL_MATRIX is required}"
  skip_file="${PUBLISH_WHEELS_SKIP_FILE:?PUBLISH_WHEELS_SKIP_FILE is required}"
  cut -f1 "$published" > "${work_dir}/published-files"
  if [[ "$matrix" == "development" ]] &&
    development_superseded "$version" "${work_dir}/published-files"; then
    : > "$skip_file"
    exit 0
  fi
fi

aws s3 ls "$bucket_path" --endpoint-url="$endpoint" \
  --cli-connect-timeout 10 --cli-read-timeout 60 > "${work_dir}/listing"
awk 'NF >= 4 { print $4 }' "${work_dir}/listing" > "$remote_files"

# Published links carry forward. Only the verified manifest can introduce links
awk -F '\t' -v current_prefix="$current_prefix" '
  FILENAME == ARGV[1] { present[$1] = 1; next }
  FILENAME == ARGV[2] {
    if (!($3 in present)) {
      print "Error: R2 is missing verified wheel " $3 > "/dev/stderr"
      exit 1
    }
    current[$3] = 1
    print $3 "\t" $1
    next
  }
  $1 in current { next }
  current_prefix != "" && index($1, current_prefix) == 1 {
    print "Error: Index contains unexpected wheel for current version: " $1 > "/dev/stderr"
    exit 1
  }
  $1 in present
' "$remote_files" "$manifest" "$published" | sort -t $'\t' -k1,1 > "$hashes"

if [[ "$plan_retention" == "--plan-retention" ]]; then
  cut -f1 "$hashes" > "${work_dir}/available-files"
  bash "${script_dir}/publish-wheels-r2-remove-old-wheels.sh" \
    plan "$remote_files" "${work_dir}/available-files"

  if [[ "$matrix" == "nightly" ]] &&
    cut -f3 "$manifest" | awk 'FILENAME == ARGV[1] { deleted[$1] = 1; next }
      $1 in deleted { expired = 1 } END { exit !expired }' "$delete_manifest" -; then
    echo "Nightly retention excludes wheels for ${version}; skipping publication"
    : > "$skip_file"
    exit 0
  fi
fi

{
  echo '<!DOCTYPE html>'
  echo '<html><head><title>NautilusTrader Packages</title></head>'
  echo '<body><h1>Packages for nautilus_trader</h1>'
  awk -F '\t' '
    FILENAME == ARGV[1] { deleted[$1] = 1; next }
    !($1 in deleted) { printf "<a href=\"%s#sha256=%s\">%s</a><br>\n", $1, $2, $1 }
  ' "$delete_manifest" "$hashes"
  echo '</body></html>'
} > "$index_file"
printf '%s\n' "$etag" > "$etag_file"

echo "Generated package index"
