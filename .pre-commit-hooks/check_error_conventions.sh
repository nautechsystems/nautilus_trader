#!/usr/bin/env bash
# Enforces error variable naming conventions:
# 1. Rust: Always use Err(e) for error variables [not Err(error), Err(err), etc.]
# 2. Python: Always use 'except Exception as e:' [not as ex, as exc, etc.]

set -euo pipefail

# Exit cleanly if ripgrep is not installed
if ! command -v rg &> /dev/null; then
  echo "WARNING: ripgrep not found, skipping error convention checks"
  exit 0
fi

# shellcheck source=.pre-commit-hooks/workspace_search.bash
source "$(dirname "${BASH_SOURCE[0]}")/workspace_search.bash" || exit 1

# Color output
RED='\033[0;31m'
NC='\033[0m' # No Color

# Track if we found violations
VIOLATIONS=0

################################################################################
# Check Rust files for Err(variable) patterns
################################################################################

# We want to catch patterns like:
# - Err(err) => ...
# - Err(error) => ...
# - if let Err(err) = ...
# - |err| or |error| in closures
# But NOT:
# - Err(e) => ...
# - Err(e @ ...) => ...
# - |e| in closures

echo "Checking Rust error variable naming..."

# Search for Err(err), Err(error), |err|, |error| patterns
rust_err_output=$(rg_workspace -n 'Err\((err|error)\)|\|(err|error)\|' crates --type rust 2> /dev/null || true)

if [[ -n "$rust_err_output" ]]; then
  while IFS=: read -r file line_num line_content; do
    [[ -z "$file" ]] && continue
    trimmed_line="${line_content#"${line_content%%[![:space:]]*}"}"

    if [[ "$line_content" =~ Err\((err|error)\) ]]; then
      var_name="${BASH_REMATCH[1]}"
      echo -e "${RED}Error:${NC} Invalid Rust error variable name in $file:$line_num"
      echo "  Found: Err($var_name) - use Err(e)"
      echo "  Line: $trimmed_line"
      echo
      VIOLATIONS=$((VIOLATIONS + 1))
    elif [[ "$line_content" =~ \|(err|error)\| ]]; then
      var_name="${BASH_REMATCH[1]}"
      echo -e "${RED}Error:${NC} Invalid Rust closure error variable in $file:$line_num"
      echo "  Found: |$var_name| - use |e|"
      echo "  Line: $trimmed_line"
      echo
      VIOLATIONS=$((VIOLATIONS + 1))
    fi
  done <<< "$rust_err_output"
fi

################################################################################
# Check Python files for 'except ... as variable:' patterns (all exception types)
################################################################################

echo "Checking Python exception variable naming..."

# Search for except blocks with 'as xxx:' where xxx is not 'e'
# Checks single-line except blocks (except ExceptionType as xxx:)
# Also handles tuples on one line: except (Type1, Type2) as xxx:
# NOTE: Does NOT detect multiline tuple syntax (rare in practice):
#   except (
#       ValueError,
#   ) as xxx:
# Negative lookahead-style: match 'as <anything but e>:'
while IFS=: read -r file line_num line_content; do
  [[ -z "$file" ]] && continue

  # Extract variable name from 'as xxx' (no trailing colon in the pattern:
  # `read` with IFS=: strips the trailing delimiter from the last field, so
  # `except X as exc:` arrives here as `except X as exc` and a regex that
  # requires the colon never matches. The rg pattern above already anchored
  # the full `as xxx:` shape.)
  if [[ "$line_content" =~ as[[:space:]]+([a-zA-Z_][a-zA-Z0-9_]*) ]]; then
    var_name="${BASH_REMATCH[1]}"

    # Skip if it's 'e'
    [[ "$var_name" == "e" ]] && continue

    trimmed_line="${line_content#"${line_content%%[![:space:]]*}"}"
    echo -e "${RED}Error:${NC} Invalid Python exception variable name in $file:$line_num"
    echo "  Found: as $var_name:"
    echo "  Expected: as e:"
    echo "  Line: $trimmed_line"
    echo
    VIOLATIONS=$((VIOLATIONS + 1))
  fi
done < <(rg_workspace -n '^[[:space:]]*except[*]?.*[[:space:]]as[[:space:]]+[a-zA-Z_][a-zA-Z0-9_]*[[:space:]]*:' \
  --type py \
  --glob '!scripts/security-audit.py' \
  . 2> /dev/null || true)

################################################################################
# Report results
################################################################################

if [ $VIOLATIONS -gt 0 ]; then
  echo -e "${RED}Found $VIOLATIONS error variable naming violation(s)${NC}"
  echo
  echo "Conventions:"
  echo "  - Rust: Use Err(e) or descriptive names (not Err(err) or Err(error))"
  echo "  - Python: Always use 'as e:' for all exception types (not as exc, as err, etc.)"
  exit 1
fi

echo "All error variable names are valid"
exit 0
