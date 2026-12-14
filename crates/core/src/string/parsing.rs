// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Core parsing functions.

use crate::correctness::{CorrectnessResult, check_predicate_true};

/// Clamps a length to `u8::MAX` with optional debug logging.
#[inline]
#[must_use]
fn clamp_precision_with_log(len: usize, context: &str, input: &str) -> u8 {
    u8::try_from(len).unwrap_or_else(|_| {
        log::debug!(
            "{context} precision clamped from {len} to {} for input: {input}",
            u8::MAX
        );
        u8::MAX
    })
}

/// Computes decimal precision from a scientific-notation string.
///
/// Precision is `max(0, mantissa_fractional_digits - exponent)`, clamped to
/// `u8::MAX` (255). When `trim_trailing_zeros` is true and the mantissa is nonzero,
/// its trailing zeros are stripped before counting, unless that leaves a precision of 0.
///
/// Absurd exponents that overflow `i64` clamp to 255 (negative) or 0 (positive)
/// without panicking.
fn precision_from_scientific(
    s: &str,
    e_pos: usize,
    trim_trailing_zeros: bool,
) -> CorrectnessResult<u8> {
    let mantissa = &s[..e_pos];
    let exponent_str = &s[e_pos + 1..];

    let frac = mantissa.split_once('.').map_or("", |(_, frac)| frac);

    let exponent: i64 = if let Ok(v) = exponent_str.parse::<i64>() {
        v
    } else {
        let (digits, is_negative) = exponent_str
            .strip_prefix('-')
            .map(|rest| (rest, true))
            .or_else(|| exponent_str.strip_prefix('+').map(|rest| (rest, false)))
            .unwrap_or((exponent_str, false));

        check_predicate_true(
            !digits.is_empty(),
            "Invalid scientific notation format: missing exponent value",
        )?;
        check_predicate_true(
            digits.chars().all(|c| c.is_ascii_digit()),
            &format!(
                "Invalid scientific notation exponent '{exponent_str}': must be a valid number"
            ),
        )?;

        return Ok(if is_negative { u8::MAX } else { 0 });
    };

    let precision_of = |frac_digits: i64| {
        frac_digits
            .saturating_sub(exponent)
            .clamp(0, i64::from(u8::MAX))
    };

    let frac_digits = i64::try_from(frac.len()).unwrap_or(i64::MAX);

    // Integer zeros count once the whole fraction is zeros: `10.00e-1` expands to `1.000`
    let trimmed = if trim_trailing_zeros && mantissa.bytes().any(|b| matches!(b, b'1'..=b'9')) {
        let trailing_zeros = mantissa
            .bytes()
            .rev()
            .filter(|&b| b != b'.')
            .take_while(|&b| b == b'0')
            .count();
        let trailing_zeros = i64::try_from(trailing_zeros).unwrap_or(i64::MAX);
        precision_of(frac_digits.saturating_sub(trailing_zeros))
    } else {
        0
    };

    let precision = if trimmed > 0 {
        trimmed
    } else {
        precision_of(frac_digits)
    };

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0..=u8::MAX above"
    )]
    let precision = precision as u8;

    Ok(precision)
}

/// Returns the decimal precision inferred from the given string.
///
/// For scientific notation (e.g., "1e-300", "1.5e-2"), the precision accounts
/// for both the mantissa's fractional digits and the signed exponent:
/// `max(0, fractional_digits - exponent)`, clamped to `u8::MAX` (255).
///
/// # Errors
///
/// Returns an error if a scientific exponent is missing or non-numeric.
pub fn precision_from_str(s: &str) -> CorrectnessResult<u8> {
    let s = s.trim();
    if let Some(e_pos) = s.find(['e', 'E']) {
        return precision_from_scientific(s, e_pos, false);
    }

    if let Some((_, decimal_part)) = s.split_once('.') {
        Ok(clamp_precision_with_log(decimal_part.len(), "Decimal", s))
    } else {
        Ok(0)
    }
}

/// Returns the minimum increment precision inferred from the given string,
/// ignoring trailing zeros.
///
/// When the value has no nonzero fractional digit, trailing zeros count instead, so `"1.00"` and
/// `"1.00e0"` return 2 and `"1.50e1"` returns 1. For scientific notation (e.g., "1e-300",
/// "1.5e-2"), the exponent applies to the mantissa's fractional digits as in
/// [`precision_from_str`]. Returns 0 when the exponent is missing or non-numeric.
#[must_use]
pub fn min_increment_precision_from_str(s: &str) -> u8 {
    let s = s.trim();
    if let Some(e_pos) = s.find(['e', 'E']) {
        return precision_from_scientific(s, e_pos, true).unwrap_or(0);
    }

    if let Some((_, decimal_part)) = s.split_once('.') {
        let significant = decimal_part.trim_end_matches('0');
        if significant.is_empty() {
            clamp_precision_with_log(decimal_part.len(), "Decimal", s)
        } else {
            clamp_precision_with_log(significant.len(), "Minimum increment", s)
        }
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("", 0)]
    #[case("0", 0)]
    #[case("1.0", 1)]
    #[case("1.00", 2)]
    #[case("1.23456789", 8)]
    #[case("123456.789101112", 9)]
    #[case("0.000000001", 9)]
    #[case("1e-1", 1)]
    #[case("1e-2", 2)]
    #[case("1e-3", 3)]
    #[case("1e8", 0)]
    #[case("1e99999999999999999999", 0)]
    #[case("1e+99999999999999999999", 0)]
    #[case("-1.23", 2)]
    #[case("-1e-2", 2)]
    #[case("1E-2", 2)]
    #[case("1.5e-2", 3)]
    #[case("1.23e-2", 4)]
    #[case("1.5e2", 0)]
    #[case("1.5E2", 0)]
    #[case("1.5e+2", 0)]
    #[case("1.5e0", 1)]
    #[case("1.5e-1", 2)]
    #[case("1.50e-2", 4)]
    #[case("1.00e0", 2)]
    #[case("  1.23", 2)]
    #[case("1.23  ", 2)]
    fn test_precision_from_str(#[case] s: &str, #[case] expected: u8) {
        let result = precision_from_str(s).unwrap();
        assert_eq!(result, expected);
    }

    #[rstest]
    #[case("", 0)]
    #[case("0", 0)]
    #[case("1.0", 1)]
    #[case("1.00", 2)]
    #[case("1.23456789", 8)]
    #[case("123456.789101112", 9)]
    #[case("0.000000001", 9)]
    #[case("1e-1", 1)]
    #[case("1e-2", 2)]
    #[case("1e-3", 3)]
    #[case("1e8", 0)]
    #[case("1e99999999999999999999", 0)]
    #[case("1e+99999999999999999999", 0)]
    #[case("-1.23", 2)]
    #[case("-1e-2", 2)]
    #[case("1E-2", 2)]
    #[case("1.5e-2", 3)]
    #[case("1.23e-2", 4)]
    #[case("1.5e2", 0)]
    #[case("1.50e-2", 3)]
    #[case("1.0e-2", 2)]
    #[case("  1.23", 2)]
    #[case("1.23  ", 2)]
    #[case("1.010", 2)]
    #[case("1.00100", 3)]
    #[case("0.0001000", 4)]
    #[case("1.000000000", 9)]
    #[case("1.00e0", 2)]
    #[case("1.00e1", 1)]
    #[case("1.50e1", 1)]
    #[case("1.5e1", 0)]
    #[case("0.00e0", 2)]
    #[case("10.00e-1", 3)]
    #[case("1200e-1", 1)]
    #[case("1200e-3", 1)]
    #[case("1.200", 1)]
    #[case("125e-1", 1)]
    #[case("0e-4", 4)]
    fn test_min_increment_precision_from_str(#[case] s: &str, #[case] expected: u8) {
        let result = min_increment_precision_from_str(s);
        assert_eq!(result, expected);
    }

    #[rstest]
    fn test_precision_from_str_large_exponent_clamped() {
        // u8::MAX is 255, so 999 should be clamped to 255
        let result = precision_from_str("1e-999").unwrap();
        assert_eq!(result, 255);
    }

    #[rstest]
    fn test_precision_from_str_very_large_exponent_clamped() {
        // Very large exponents should also be clamped to u8::MAX
        let result = precision_from_str("1e-300").unwrap();
        assert_eq!(result, 255);

        let result = precision_from_str("1e-1000000").unwrap();
        assert_eq!(result, 255);
    }

    #[rstest]
    fn test_precision_from_str_invalid_exponent_not_numeric() {
        let error = precision_from_str("1e-abc").unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid scientific notation exponent '-abc': must be a valid number"
        );
    }

    #[rstest]
    fn test_precision_from_str_malformed_scientific_notation() {
        let error = precision_from_str("1e-").unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid scientific notation format: missing exponent value"
        );
    }

    #[rstest]
    fn test_precision_from_str_edge_case_max_u8() {
        // u8::MAX = 255, should work
        let result = precision_from_str("1e-255").unwrap();
        assert_eq!(result, 255);
    }

    #[rstest]
    fn test_precision_from_str_just_above_max_u8() {
        // 256 should be clamped to 255
        let result = precision_from_str("1e-256").unwrap();
        assert_eq!(result, 255);
    }

    #[rstest]
    fn test_precision_from_str_u32_overflow() {
        // Exponent > u32::MAX (4294967296) should be clamped to 255
        let result = precision_from_str("1e-4294967296").unwrap();
        assert_eq!(result, 255);
    }

    #[rstest]
    fn test_precision_from_str_u64_overflow() {
        // Exponent > u64::MAX should be clamped to 255
        let result = precision_from_str("1e-99999999999999999999").unwrap();
        assert_eq!(result, 255);
    }

    #[rstest]
    fn test_min_increment_precision_from_str_large_exponent() {
        // Large exponents should be clamped to u8::MAX (255), not return 0
        let result = min_increment_precision_from_str("1e-300");
        assert_eq!(result, 255);
    }

    #[rstest]
    fn test_min_increment_precision_from_str_very_large_exponent() {
        // Very large exponents should also be clamped to 255
        let result = min_increment_precision_from_str("1e-99999999999999999999");
        assert_eq!(result, 255);
    }

    #[rstest]
    fn test_min_increment_precision_from_str_consistency() {
        // Should match precision_from_str for large exponents
        let input = "1e-1000";
        let precision = precision_from_str(input).unwrap();
        let min_precision = min_increment_precision_from_str(input);
        assert_eq!(precision, min_precision);
        assert_eq!(precision, 255);
    }

    #[rstest]
    fn test_precision_from_str_i64_min_exponent_clamped() {
        // Exponent equal to i64::MIN must saturate, not overflow the subtraction
        let result = precision_from_str("1e-9223372036854775808").unwrap();
        assert_eq!(result, 255);
    }

    #[rstest]
    fn test_min_increment_precision_from_str_empty_exponent() {
        // Empty exponent should return 0, not u8::MAX
        let result = min_increment_precision_from_str("1e-");
        assert_eq!(result, 0);
    }

    #[rstest]
    #[case(
        "1E-ABC",
        "Invalid scientific notation exponent '-ABC': must be a valid number"
    )]
    #[case(
        "1eE-2",
        "Invalid scientific notation exponent 'E-2': must be a valid number"
    )]
    #[case("1E-", "Invalid scientific notation format: missing exponent value")]
    fn test_scientific_precision_reports_original_exponent(
        #[case] input: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(min_increment_precision_from_str(input), 0);
        let error = precision_from_str(input).unwrap_err();
        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    #[case("1.\u{e9}00", 2)]
    #[case("1.\u{660}00", 2)]
    #[case("1.00\u{660}", 4)]
    #[case("1.", 0)]
    fn test_minimum_precision_preserves_utf8_byte_length(
        #[case] input: &str,
        #[case] expected: u8,
    ) {
        assert_eq!(min_increment_precision_from_str(input), expected);
    }

    #[rstest]
    fn test_minimum_precision_clamps_all_zero_fraction() {
        let input = format!("1.{}", "0".repeat(256));
        assert_eq!(min_increment_precision_from_str(&input), u8::MAX);
    }
}
