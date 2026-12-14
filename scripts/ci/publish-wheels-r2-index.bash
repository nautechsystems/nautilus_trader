#!/usr/bin/env bash

development_version_pattern='\.dev[0-9]{8}\+[0-9]+$'

read_index() {
  local destination=$1
  local bucket=$2
  local prefix=$3
  local endpoint=$4
  local etag

  if etag="$(aws s3api get-object --bucket "$bucket" --key "${prefix}/index.html" \
    "$destination" --query ETag --output text --endpoint-url="$endpoint" \
    --cli-connect-timeout 10 --cli-read-timeout 60 2> "${destination}.error")"; then
    if [[ -z "$etag" || "$etag" == "None" || "$etag" == "*" ]]; then
      echo "Error: R2 index response is missing an ETag" >&2
      return 1
    fi
  elif grep -Eq '\((NoSuchKey|404)\)' "${destination}.error"; then
    etag='*'
    : > "$destination"
  else
    cat "${destination}.error" >&2
    return 1
  fi
  printf '%s\n' "$etag"
}

index_hashes() {
  awk -F '["#]' '
    $1 == "<a href=" && $2 ~ /^nautilus_trader-[A-Za-z0-9_.+]+-[A-Za-z0-9_.-]+\.whl$/ &&
      $3 ~ /^sha256=[a-f0-9]+$/ && length($3) == 71 && $4 == ">" $2 "</a><br>" && NF == 4 {
      if (++seen[$2] > 1) {
        print "Error: Existing index has duplicate links for " $2 > "/dev/stderr"
        exit 1
      }
      print $2 "\t" substr($3, 8)
    }
  ' "$1"
}

development_superseded() {
  local version=$1
  local wheel_names=$2
  local filename
  local remote

  while IFS= read -r filename; do
    remote="${filename#nautilus_trader-}"
    remote="${remote%%-*}"
    if development_version_precedes "$version" "$remote"; then
      echo "More recent development wheels (${remote##*.dev}) already exist; skipping ${version}"
      return 0
    fi
  done < "$wheel_names"
  return 1
}

development_version_precedes() {
  local left=$1
  local right=$2
  [[ "$left" =~ $development_version_pattern && "$right" =~ $development_version_pattern ]] ||
    return 1

  local left_run="${left##*+}"
  local right_run="${right##*+}"
  local left_date="${left##*.dev}"
  local right_date="${right##*.dev}"

  # GitHub run numbers increase across workflow runs and stay fixed across retries
  ((10#$left_run < 10#$right_run)) ||
    { ((10#$left_run == 10#$right_run)) && [[ "${left_date%+*}" < "${right_date%+*}" ]]; }
}
