#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
work_dir="$(mktemp -d)"
trap 'rm -r "$work_dir"' EXIT

mkdir "$work_dir/bin"
printf '%s\n' '#!/usr/bin/env bash' 'echo 20270102' > "$work_dir/bin/date"
cat > "$work_dir/bin/aws" << 'MOCK'
#!/usr/bin/env bash
echo "$4" >> uploads
MOCK
chmod +x "$work_dir/bin/date" "$work_dir/bin/aws"
export PATH="$work_dir/bin:$PATH"
export CLOUDFLARE_R2_BUCKET_NAME=test CLOUDFLARE_R2_URL=https://test.invalid
export CLOUDFLARE_R2_PREFIX=cli GITHUB_RUN_NUMBER=123

while read -r version branch expected; do
  mkdir -p "$work_dir/$branch-$version/dist/cli"
  (
    cd "$work_dir/$branch-$version"
    printf '[workspace.package]\nversion = "%s"\n' "$version" > Cargo.toml
    echo test > dist/cli/nautilus-test.zip

    GITHUB_REF_NAME="$branch" bash "$script_dir/publish-cli-r2-upload.sh" > /dev/null

    if [[ "$(jq -r .version dist/cli/latest/manifest.json)" != "$expected" ]] ||
      ! grep -Fxq "s3://test/cli/$expected/nautilus-cli-$expected-test.zip" uploads; then
      echo "::error::Expected CLI version $expected for $version on $branch." >&2
      exit 1
    fi
  )
done << 'CASES'
1.2.3-dev develop 1.2.3.dev20270102+123
1.2.3-dev nightly 1.2.3a20270102
1.2.3 develop 1.2.3.dev20270102+123
1.2.3 nightly 1.2.3a20270102
1.2.3 master 1.2.3
CASES
