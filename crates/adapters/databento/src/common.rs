// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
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

//! Common functions to support Databento adapter operations.

use std::{fmt::Debug, fs, path::Path, sync::LazyLock};

use databento::{dbn, historical::DateTimeRange};
use indexmap::IndexMap;
use nautilus_core::{
    UnixNanos,
    string::secret::{REDACTED, SecretString},
};
use nautilus_model::{
    enums::BarAggregation,
    identifiers::{ClientId, Venue},
};
use time::OffsetDateTime;
use ustr::Ustr;
use zeroize::ZeroizeOnDrop;

use crate::types::{DatabentoPublisher, PublisherId};

/// Venue identifier string.
pub const DATABENTO: &str = "DATABENTO";

/// Static venue instance.
pub static DATABENTO_VENUE: LazyLock<Venue> = LazyLock::new(|| Venue::new(Ustr::from(DATABENTO)));

/// Static client ID instance.
pub static DATABENTO_CLIENT_ID: LazyLock<ClientId> =
    LazyLock::new(|| ClientId::new(Ustr::from(DATABENTO)));

pub const ALL_SYMBOLS: &str = "ALL_SYMBOLS";

/// Loads Databento publishers from a JSON file.
///
/// # Errors
///
/// Returns an error if the file cannot be read or parsed as JSON.
pub fn load_publishers(filepath: impl AsRef<Path>) -> anyhow::Result<Vec<DatabentoPublisher>> {
    let file_content = fs::read_to_string(filepath)?;
    Ok(serde_json::from_str(&file_content)?)
}

/// Builds the publisher-to-venue map used by Databento decoders.
#[must_use]
pub fn build_publisher_venue_map(
    publishers: &[DatabentoPublisher],
) -> IndexMap<PublisherId, Venue> {
    publishers
        .iter()
        .map(|p| (p.publisher_id, Venue::from(p.venue.as_str())))
        .collect()
}

/// API credentials required for Databento API requests.
#[derive(Clone, ZeroizeOnDrop)]
pub struct Credential {
    api_key: SecretString,
}

impl Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(Credential))
            .field("api_key", &REDACTED)
            .finish()
    }
}

impl Credential {
    /// Creates a new [`Credential`] instance from the API key.
    #[must_use]
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: SecretString::from(api_key.into()),
        }
    }

    /// Returns the API key associated with this credential.
    #[must_use]
    pub fn api_key(&self) -> &str {
        self.api_key.expose_secret()
    }

    /// Returns a masked version of the API key for logging purposes.
    ///
    /// Shows first 4 and last 4 characters with ellipsis in between.
    /// For keys shorter than 8 characters, shows asterisks only.
    #[must_use]
    pub fn api_key_masked(&self) -> String {
        nautilus_core::string::secret::mask_api_key(self.api_key())
    }
}

/// # Errors
///
/// Returns an error if converting `start` or `end` to `OffsetDateTime` fails.
pub fn get_date_time_range(start: UnixNanos, end: UnixNanos) -> anyhow::Result<DateTimeRange> {
    Ok(DateTimeRange::from((
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(start.as_u64()))?,
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(end.as_u64()))?,
    )))
}

/// Returns the Databento OHLCV schema for a bar aggregation.
///
/// # Errors
///
/// Returns an error if Databento has no OHLCV schema for `aggregation`.
pub fn ohlcv_schema_from_aggregation(aggregation: BarAggregation) -> anyhow::Result<dbn::Schema> {
    match aggregation {
        BarAggregation::Second => Ok(dbn::Schema::Ohlcv1S),
        BarAggregation::Minute => Ok(dbn::Schema::Ohlcv1M),
        BarAggregation::Hour => Ok(dbn::Schema::Ohlcv1H),
        BarAggregation::Day => Ok(dbn::Schema::Ohlcv1D),
        _ => anyhow::bail!("Unsupported bar aggregation for Databento OHLCV: {aggregation:?}"),
    }
}

#[cfg(test)]
mod tests {
    use rstest::*;

    use super::*;

    #[rstest]
    #[case(
        UnixNanos::default(),
        UnixNanos::default(),
        "DateTimeRange { start: 1970-01-01 0:00:00.0 +00:00:00, end: 1970-01-01 0:00:00.0 +00:00:00 }"
    )]
    #[case(UnixNanos::default(), 1_000_000_000.into(), "DateTimeRange { start: 1970-01-01 0:00:00.0 +00:00:00, end: 1970-01-01 0:00:01.0 +00:00:00 }")]
    fn test_get_date_time_range(
        #[case] start: UnixNanos,
        #[case] end: UnixNanos,
        #[case] range_str: &str,
    ) {
        let range = get_date_time_range(start, end).unwrap();
        assert_eq!(format!("{range:?}"), range_str);
    }

    #[rstest]
    fn test_credential_retains_secret_allocation() {
        let mut api_key = String::with_capacity(256);
        api_key.push_str("test-api-key");
        let allocation = (api_key.as_ptr(), api_key.capacity());

        let mut credential = Credential::new(api_key);
        let retained = std::mem::take(&mut credential.api_key).into_inner();

        assert_eq!(retained, "test-api-key");
        assert_eq!((retained.as_ptr(), retained.capacity()), allocation);
    }

    #[rstest]
    fn test_credential_api_key_masked_short() {
        let credential = Credential::new("short");
        assert_eq!(credential.api_key_masked(), "*****");
    }

    #[rstest]
    fn test_credential_api_key_masked_long() {
        let credential = Credential::new("abcdefghijklmnop");
        assert_eq!(credential.api_key_masked(), "abcd...mnop");
    }

    #[rstest]
    fn test_credential_debug_redaction() {
        let credential = Credential::new("test_api_key");
        let debug_str = format!("{credential:?}");
        assert!(debug_str.contains(REDACTED));
        assert!(!debug_str.contains("test_api_key"));
    }
}
