#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT

cat > "$fixture/cargo" << 'SH'
#!/bin/sh
case "$*" in
  'upgrade --dry-run --incompatible --pinned allow -vv')
    echo 'name old req compatible latest new req'
    echo 'local 1.0.0 - - 1.0.0'
    echo 'example 1.0 1.0.2 1.0.2 1.0'
    echo 'bon =3.9.3 3.9.3 3.11.0 =3.11.0' ;;
  tree*)
    echo '1local v1.0.0'
    echo '1example v1.0.1+spec-1'
    echo '1bon v3.9.3' ;;
  *) exit 1 ;;
esac
SH
cat > "$fixture/uv" << 'SH'
#!/bin/sh
echo '├── maturin v1.16.0 (group: dev) (latest: v1.17.0)'
echo '└── other[extra] v2.0'
SH
cat > "$fixture/curl" << 'SH'
#!/bin/sh
while [ "$1" != "-o" ]; do
  url=$1
  shift
done
case "$url" in
  */crates/example)
    jq -n '{versions: ["1.0.0", "1.0.1+spec-2", "1.0.2+spec-1", "1.0.3-rc.1"]
      | map({num:., created_at: (now - 4*86400 | todate)})}' ;;
  */crates/bon)
    jq -n '{versions: [{num:"3.11.0", created_at: (now - 86400 | todate)}]}' ;;
  */maturin/json)
    jq -n 'def files($days): [{upload_time_iso_8601: (now - $days*86400 | todate)}];
      {releases: {
        "1.17.1": files(4), "1.17.0": files(8), "1.17.10": files(1),
        "1.18.0rc1": files(2), "1.18.0": [{yanked:true}], "1.16.0": files(20)
      }}' ;;
  */other/json)
    jq -n 'def files: [{upload_time_iso_8601: (now - 3600 | todate)}];
      {releases: {"2.0.0": files, "2.0.post1": files}}' ;;
  *) exit 1 ;;
esac > "$2"
SH
chmod +x "$fixture"/{cargo,uv,curl}

mkdir "$fixture/python"
printf '%s\n' '[workspace.metadata.cooldown]' 'days = 3' > "$fixture/Cargo.toml"
printf '%s\n' 'exclude-newer = "7 days"' 'dev = ["maturin==1.16.0"]' > "$fixture/python/pyproject.toml"
script="$PWD/scripts/check-outdated.sh"
(cd "$fixture" && PATH="$fixture:$PATH" sh "$script") > "$fixture/report"
awk '
  $1 == "source" { if ($NF != "age") exit 1; rows = 1; next }
  rows { print substr($0, 1, 86), $(NF-1), $NF }
' "$fixture/report" > "$fixture/rows"
diff -u - "$fixture/rows" << 'ROWS'
cargo   example                          1.0.1+spec-1             1.0.2+spec-1         ** UPGRADABLE
cargo   bon                              =3.9.3 (pinned)          3.11.0               ** RECENT
pypi    maturin                          ==1.16.0 (pinned)        1.17.10              ** RECENT
                                                                  1.17.1               ** RECENT
                                                                  1.17.0               ** UPGRADABLE
pypi    other                            2.0                      2.0.post1            ** RECENT
ROWS
