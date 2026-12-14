#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
cd "$fixture"

cat > sample.rs << 'EOF'
#![doc = r#"
// --- Literal
"#]
// ----
// Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
// Licensed under the GNU Lesser General Public License Version 3.0.
// ----
#[cfg_attr(rustfmt, cfg_attr(any(), rustfmt::skip))]
// ==== Attached to the skipped function
fn skipped() {
    // ---- Exempt
}
/*
// ---- Block comment
*/
#[cfg_attr(any(), ::rustfmt::skip)]
fn checked() {
    // === Rust banner ===
}
EOF

cat > match_arm.rs << 'EOF'
fn check(value: u8) {
    match value {
        #[rustfmt::skip]
        0 => {
            // ==== Exempt
        }
        _ => {
            // ==== Match arm banner
        }
    }
}
EOF

cat > struct_fields.rs << 'EOF'
struct Tuple(
    #[rustfmt::skip]
    pub [u8; {
        // ==== Exempt length
        1
    }],
);
fn check() {
    let _ = Table {
        #[rustfmt::skip]
        rows: [
            // ==== Exempt initializer
            1,
        ],
        count: [
            // ==== Unskipped initializer
            1,
        ],
    };
}
EOF

cat > sample.py << 'EOF'
"""
# === Literal
"""
# ---
# title: Settlement
# description: |
#   ---
# jupyter:
#   jupytext:
#     formats: py:percent
# ---
# === Python banner ===
EOF

cat > unspaced.py << 'EOF'
#---
# jupyter:
#   jupytext:
#     formats: py:percent
#---
# === Python banner ===
EOF

cat > sample.bash << 'EOF'
cat <<'TEXT'
# ---- Shell heredoc
TEXT
cat <<"TEXT"
# ---- Double-quoted shell heredoc
TEXT
EOF
printf '%s' '# ---- Shell banner without newline' >> sample.bash

cat > sample.dockerfile << 'EOF'
FROM alpine
COPY <<DOCKER_CONTENT /sample
# ---- Docker heredoc
DOCKER_CONTENT
  # ---- Docker banner
EOF

cat > sample.toml << 'EOF'
name = """
# ---- TOML string
"""
# ---- TOML banner
EOF

cat > sample.yaml << 'EOF'
content: |
  # --- YAML scalar
# === YAML banner
EOF

cat > sample.sql << 'EOF'
SELECT $content$
------------------- SQL string
$content$;
------------------- SQL banner
SELECT 'DO', $$
-- ==== SQL string near DO
$$;
DO $$
BEGIN
    -- ==== Dollar-quoted procedure body
END
$$;
EOF

cat > Makefile << 'EOF'
#== Build
# === Makefile banner ===
define = ordinary assignment
# ==== Banner after assignment
	define fixture
	endef
# ==== Make variable value
endef
export define exported
# ==== Exported variable value
endef
override define overridden
# ==== Overridden variable value
endef
build:
	# ==== Recipe banner
	@true
EOF

printf '%s\n' '# === CODEOWNERS banner ===' > CODEOWNERS
printf '%s\n' '// === JavaScript banner ===' > sample.mjs
mkdir generated
printf '%s\n' '// === Generated banner ===' > generated/sample.rs

cat > expected.txt << 'EOF'
sample.rs:18: box-style banner comment
match_arm.rs:8: box-style banner comment
struct_fields.rs:16: box-style banner comment
sample.py:12: box-style banner comment
unspaced.py:6: box-style banner comment
sample.bash:7: box-style banner comment
sample.dockerfile:5: box-style banner comment
sample.toml:4: box-style banner comment
sample.yaml:3: box-style banner comment
sample.sql:4: box-style banner comment
Makefile:2: box-style banner comment
Makefile:4: box-style banner comment
Makefile:16: box-style banner comment
CODEOWNERS:1: box-style banner comment
sample.mjs:1: box-style banner comment
generated/sample.rs:1: box-style banner comment
EOF

status=0
uv run --script "$ROOT/.pre-commit-hooks/check_banner_comments.py" \
  sample.rs match_arm.rs struct_fields.rs sample.py unspaced.py sample.bash sample.dockerfile \
  sample.toml sample.yaml sample.sql Makefile \
  CODEOWNERS sample.mjs generated/sample.rs > output.txt || status=$?
if [ "$status" -ne 1 ]; then
  cat output.txt
  printf 'Expected banner check exit status 1, received %s\n' "$status" >&2
  exit 1
fi
diff -u expected.txt output.txt

printf '%s\n' 'fn main() {}' > clean.rs
uv run --script "$ROOT/.pre-commit-hooks/check_banner_comments.py" clean.rs > output.txt
test ! -s output.txt
echo 'Banner comment tests passed'
