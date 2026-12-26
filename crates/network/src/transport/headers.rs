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

//! Shared HTTP upgrade header validation and merging across WebSocket backends.

#[cfg(feature = "transport-sockudo")]
use std::ops::Deref;

use ahash::AHashSet;
use http::{HeaderName, HeaderValue};
use nautilus_core::string::secret::SecretString;

// WebSocket upgrade headers the transport always sets, plus body-framing headers that have
// no place on a GET upgrade.
pub(crate) const RESERVED_UPGRADE_HEADERS: &[&str] = &[
    "host",
    "upgrade",
    "connection",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-protocol",
    "sec-websocket-extensions",
    "content-length",
    "transfer-encoding",
    "te",
    "trailer",
];

// Wraps temporary plaintext header values so drop performs best-effort zeroization.
// Uses inline stack storage for small batches so merging into an empty or small base
// avoids heap vector allocation.
#[cfg(feature = "transport-sockudo")]
#[expect(
    clippy::large_enum_variant,
    reason = "ephemeral stack buffer dropped before network I/O to avoid heap allocation"
)]
pub(crate) enum ZeroizingHeaders {
    Inline {
        entries: [(String, String); LINEAR_DUPLICATE_SCAN_LIMIT],
        len: usize,
    },
    Heap(Vec<(String, String)>),
}

#[cfg(feature = "transport-sockudo")]
impl Deref for ZeroizingHeaders {
    type Target = [(String, String)];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Inline { entries, len } => &entries[..*len],
            Self::Heap(entries) => entries,
        }
    }
}

#[cfg(feature = "transport-sockudo")]
impl AsRef<[(String, String)]> for ZeroizingHeaders {
    fn as_ref(&self) -> &[(String, String)] {
        self
    }
}

#[cfg(feature = "transport-sockudo")]
impl Drop for ZeroizingHeaders {
    fn drop(&mut self) {
        let entries = match self {
            Self::Inline { entries, len } => &mut entries[..*len],
            Self::Heap(entries) => entries.as_mut_slice(),
        };

        for (_, value) in entries {
            let owned = std::mem::take(value);
            drop(SecretString::from(owned));
        }
    }
}

#[cfg(feature = "transport-sockudo")]
const MAX_HEADER_NAME_LEN: usize = u16::MAX as usize;
const LINEAR_DUPLICATE_SCAN_LIMIT: usize = 8;

#[cfg(feature = "transport-sockudo")]
const fn is_header_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

#[cfg(feature = "transport-sockudo")]
const fn is_header_value_byte(b: u8) -> bool {
    (b >= 0x20 && b != 0x7f) || b == b'\t'
}

#[cfg(feature = "transport-sockudo")]
fn is_reserved_upgrade_header(name: &str) -> bool {
    RESERVED_UPGRADE_HEADERS
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

#[cfg(feature = "transport-sockudo")]
pub(crate) fn validate_upgrade_header(name: &str, value: &str) -> Result<(), &'static str> {
    let name_bytes = name.as_bytes();
    if name_bytes.is_empty()
        || name_bytes.len() > MAX_HEADER_NAME_LEN
        || !name_bytes.iter().copied().all(is_header_name_byte)
    {
        return Err("invalid header name");
    }

    if is_reserved_upgrade_header(name) {
        return Err("reserved upgrade header not allowed in extra_headers");
    }

    if !value.as_bytes().iter().copied().all(is_header_value_byte) {
        return Err("invalid header value");
    }

    Ok(())
}

pub(crate) fn validate_provider_headers(
    headers: &[(String, SecretString)],
) -> Result<Vec<(HeaderName, HeaderValue)>, &'static str> {
    let mut validated: Vec<(HeaderName, HeaderValue)> = Vec::with_capacity(headers.len());
    let mut seen = (headers.len() > LINEAR_DUPLICATE_SCAN_LIMIT)
        .then(|| AHashSet::with_capacity(headers.len()));

    for (name, value) in headers {
        let parsed_name = name
            .parse::<HeaderName>()
            .map_err(|_| "invalid header name")?;

        if RESERVED_UPGRADE_HEADERS.contains(&parsed_name.as_str()) {
            return Err("reserved upgrade header not allowed in extra_headers");
        }

        let mut parsed_value = HeaderValue::from_bytes(value.expose_secret().as_bytes())
            .map_err(|_| "invalid header value")?;

        if let Some(seen) = &mut seen {
            if !seen.insert(parsed_name.clone()) {
                return Err("duplicate upgrade header");
            }
        } else if validated
            .iter()
            .any(|(existing, _)| *existing == parsed_name)
        {
            return Err("duplicate upgrade header");
        }

        parsed_value.set_sensitive(true);
        validated.push((parsed_name, parsed_value));
    }

    Ok(validated)
}

#[cfg(feature = "transport-sockudo")]
pub(crate) fn merge_upgrade_headers(
    mut base: Vec<(String, String)>,
    provider: Vec<(String, SecretString)>,
) -> Result<ZeroizingHeaders, &'static str> {
    let mut seen = (provider.len() > LINEAR_DUPLICATE_SCAN_LIMIT)
        .then(|| AHashSet::with_capacity(provider.len()));

    for (index, (name, value)) in provider.iter().enumerate() {
        validate_upgrade_header(name, value.expose_secret())?;
        if let Some(seen) = &mut seen {
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err("duplicate upgrade header");
            }
        } else if provider[..index]
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            return Err("duplicate upgrade header");
        }
    }

    base.retain(|(existing, _)| {
        !provider
            .iter()
            .any(|(name, _)| existing.eq_ignore_ascii_case(name))
    });

    let total_len = base.len() + provider.len();
    if total_len <= LINEAR_DUPLICATE_SCAN_LIMIT {
        let mut entries: [(String, String); LINEAR_DUPLICATE_SCAN_LIMIT] =
            std::array::from_fn(|_| (String::new(), String::new()));
        let mut len = 0;
        for pair in base {
            entries[len] = pair;
            len += 1;
        }

        for (name, value) in provider {
            entries[len] = (name, value.into_inner());
            len += 1;
        }

        return Ok(ZeroizingHeaders::Inline { entries, len });
    }

    base.reserve(provider.len());
    for (name, value) in provider {
        base.push((name, value.into_inner()));
    }

    Ok(ZeroizingHeaders::Heap(base))
}

#[cfg(test)]
mod tests {
    use nautilus_core::string::secret::SecretString;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::host("Host")]
    #[case::upgrade("Upgrade")]
    #[case::connection("Connection")]
    #[case::sec_websocket_key("Sec-WebSocket-Key")]
    #[case::sec_websocket_version("Sec-WebSocket-Version")]
    #[case::sec_websocket_protocol("Sec-WebSocket-Protocol")]
    #[case::sec_websocket_extensions("Sec-WebSocket-Extensions")]
    #[case::content_length("Content-Length")]
    #[case::transfer_encoding("Transfer-Encoding")]
    #[case::te("TE")]
    #[case::trailer("Trailer")]
    fn validate_provider_headers_rejects_reserved_headers(#[case] name: &str) {
        let batch = vec![(name.to_string(), SecretString::from("value"))];
        let err = validate_provider_headers(&batch).unwrap_err();
        assert_eq!(err, "reserved upgrade header not allowed in extra_headers");
    }

    #[rstest]
    fn validate_provider_headers_rejects_case_insensitive_duplicates() {
        let batch = vec![
            ("X-Auth".to_string(), SecretString::from("first")),
            ("x-auth".to_string(), SecretString::from("second")),
        ];
        let err = validate_provider_headers(&batch).unwrap_err();
        assert_eq!(err, "duplicate upgrade header");
    }

    #[rstest]
    fn validate_provider_headers_marks_values_sensitive() {
        let batch = vec![("X-Auth".to_string(), SecretString::from("secret-token"))];
        let validated = validate_provider_headers(&batch).unwrap();
        assert_eq!(validated.len(), 1);
        assert_eq!(validated[0].0.as_str(), "x-auth");
        assert!(validated[0].1.is_sensitive());
    }

    #[cfg(feature = "transport-sockudo")]
    #[rstest]
    fn merge_upgrade_headers_overrides_base_case_insensitively() {
        let base = vec![
            ("User-Agent".to_string(), "Nautilus".to_string()),
            ("X-Auth".to_string(), "stale".to_string()),
        ];
        let provider = vec![
            ("x-auth".to_string(), SecretString::from("fresh")),
            ("X-Sig".to_string(), SecretString::from("sig")),
        ];

        let merged = merge_upgrade_headers(base, provider).unwrap();
        assert_eq!(
            &*merged,
            &[
                ("User-Agent".to_string(), "Nautilus".to_string()),
                ("x-auth".to_string(), "fresh".to_string()),
                ("X-Sig".to_string(), "sig".to_string()),
            ]
        );
    }

    #[cfg(feature = "transport-sockudo")]
    #[rstest]
    fn merge_upgrade_headers_handles_empty_base_and_large_heap_batch() {
        let small = merge_upgrade_headers(
            Vec::new(),
            vec![("X-Auth".to_string(), SecretString::from("token"))],
        )
        .unwrap();
        assert!(matches!(small, ZeroizingHeaders::Inline { len: 1, .. }));
        assert_eq!(&*small, &[("X-Auth".to_string(), "token".to_string())]);

        let large_provider: Vec<_> = (0..10)
            .map(|i| (format!("X-H-{i}"), SecretString::from(format!("v-{i}"))))
            .collect();
        let large = merge_upgrade_headers(Vec::new(), large_provider).unwrap();
        assert!(matches!(large, ZeroizingHeaders::Heap(_)));
        assert_eq!(large.len(), 10);
        assert_eq!(large[9], ("X-H-9".to_string(), "v-9".to_string()));
    }

    #[cfg(feature = "transport-sockudo")]
    #[rstest]
    fn byte_validators_match_http_crate_for_all_bytes() {
        for byte in 0..=u8::MAX {
            assert_eq!(
                is_header_name_byte(byte),
                HeaderName::from_bytes(&[byte]).is_ok(),
                "header name byte mismatch for {byte:#04x}"
            );
            assert_eq!(
                is_header_value_byte(byte),
                HeaderValue::from_bytes(&[byte]).is_ok(),
                "header value byte mismatch for {byte:#04x}"
            );
        }
    }

    #[cfg(feature = "transport-sockudo")]
    #[rstest]
    #[case::empty(0, false)]
    #[case::max_valid_len(65_535, true)]
    #[case::exceeds_max_len(65_536, false)]
    fn validate_upgrade_header_matches_http_crate_length_boundaries(
        #[case] len: usize,
        #[case] expected_ok: bool,
    ) {
        let name = "a".repeat(len);
        assert_eq!(
            HeaderName::from_bytes(name.as_bytes()).is_ok(),
            expected_ok,
            "http::HeaderName boundary expectation mismatch for len={len}"
        );
        assert_eq!(
            validate_upgrade_header(&name, "value").is_ok(),
            expected_ok,
            "validate_upgrade_header boundary mismatch for len={len}"
        );
    }
}
