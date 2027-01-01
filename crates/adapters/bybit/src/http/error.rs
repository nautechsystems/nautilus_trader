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

//! Error structures and enumerations for the Bybit integration.
//!
//! The JSON error schema is described in the Bybit documentation under
//! *Error Codes* - <https://bybit-exchange.github.io/docs/v5/error>.
//! The types below mirror that structure and are reused across the entire
//! crate.

use nautilus_model::identifiers::VenueOrderId;
use nautilus_network::http::HttpClientError;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::common::enums::BybitOrderStatus;

/// Build error for query parameter validation.
#[derive(Clone, Debug, Error)]
pub enum BybitBuildError {
    /// Missing required category.
    #[error("Missing required category")]
    MissingCategory,
    /// Missing required symbol.
    #[error("Missing required symbol")]
    MissingSymbol,
    /// Missing required interval.
    #[error("Missing required interval")]
    MissingInterval,
    /// Invalid limit value.
    #[error("Invalid limit: must be between 1 and 1000")]
    InvalidLimit,
    /// Invalid time range: `start` should be less than `end`.
    #[error("Invalid time range: start ({start}) must be less than end ({end})")]
    InvalidTimeRange { start: i64, end: i64 },
    /// Both orderId and orderLinkId specified.
    #[error("Cannot specify both 'orderId' and 'orderLinkId'")]
    BothOrderIds,
    /// Missing required order identifier.
    #[error("Missing required order identifier (orderId or orderLinkId)")]
    MissingOrderId,
}

/// Represents the JSON structure of an error response returned by the Bybit API.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/error>
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitErrorResponse {
    /// Error code returned by Bybit.
    pub ret_code: i32,
    /// A human-readable explanation of the error condition.
    pub ret_msg: String,
    /// Extended error information.
    #[serde(default)]
    pub ret_ext_info: Option<serde_json::Value>,
}

/// A typed error enumeration for the Bybit HTTP client.
#[derive(Clone, Debug, Error)]
pub enum BybitHttpError {
    /// Error variant when credentials are missing but the request is authenticated.
    #[error("Missing credentials for authenticated request")]
    MissingCredentials,
    /// Errors returned directly by Bybit (non-zero code).
    #[error("Bybit error {error_code}: {message}")]
    BybitError { error_code: i32, message: String },
    /// Failure during JSON serialization/deserialization.
    #[error("JSON error: {0}")]
    JsonError(String),
    /// Parameter validation error.
    #[error("Parameter validation error: {0}")]
    ValidationError(String),
    /// Build error for query parameters.
    #[error("Build error: {0}")]
    BuildError(#[from] BybitBuildError),
    /// Request was canceled, typically due to shutdown or disconnect.
    #[error("Request canceled: {0}")]
    Canceled(String),
    /// Generic network error (for retries, cancellations, etc).
    #[error("Network error: {0}")]
    NetworkError(String),
    /// Any unknown HTTP status or unexpected response from Bybit.
    #[error("Unexpected HTTP status code {status}: {body}")]
    UnexpectedStatus { status: u16, body: String },
}

#[derive(Debug, Error)]
#[error("Bybit Demo terminal order history is unavailable")]
pub(crate) struct BybitDemoTerminalHistoryUnavailable;

#[derive(Debug, Error)]
#[error("Bybit order history returned nonmatching orders")]
pub(crate) struct BybitNonmatchingOrderHistory;

#[derive(Debug, Error)]
#[error("Spot stop {venue_order_id} returned status {status:?}")]
pub(crate) struct BybitSpotStopRejection {
    pub(crate) venue_order_id: VenueOrderId,
    pub(crate) status: BybitOrderStatus,
}

pub(crate) fn is_pending_cancel_confirmation(error: &anyhow::Error, spot: bool) -> bool {
    error.is::<BybitDemoTerminalHistoryUnavailable>()
        || (spot && error.is::<BybitNonmatchingOrderHistory>())
}

/// Error raised while submitting a Bybit order.
#[derive(Debug, Error)]
pub enum BybitSubmitOrderError {
    /// Local validation failed before transmission.
    #[error("{reason}")]
    NotSent {
        /// Local validation failure reason.
        reason: String,
    },
    /// Bybit accepted the request envelope, but did not return an order ID.
    #[error("No order_id in response")]
    MissingOrderId,
    /// Bybit returned an order that is rejected with no fills.
    #[error("Order rejected: {reason}")]
    Rejected {
        /// Venue reject reason.
        reason: String,
    },
    /// Bybit returned an order ID, but the immediate order lookup failed.
    #[error("Order lookup failed after submission: {source}")]
    PostSubmitLookup {
        /// Source lookup error.
        #[source]
        source: anyhow::Error,
    },
}

/// Error raised after Bybit accepts a cancel request envelope.
#[derive(Debug, Error)]
pub enum BybitCancelOrderError {
    /// Bybit accepted the request envelope, but did not return an order ID.
    #[error("No order_id in cancel response")]
    MissingOrderId,
    /// Bybit returned an order ID, but terminal status confirmation failed or timed out.
    #[error("Order lookup failed after cancellation: {source}")]
    PostCancelLookup {
        /// Source lookup error.
        #[source]
        source: anyhow::Error,
    },
}

/// Error raised after Bybit accepts a modify request envelope.
#[derive(Debug, Error)]
pub enum BybitModifyOrderError {
    /// Bybit accepted the request envelope, but did not return an order ID.
    #[error("No order_id in amend response")]
    MissingOrderId,
    /// Bybit returned an order ID, but the immediate order lookup failed.
    #[error("Order lookup failed after amendment: {source}")]
    PostModifyLookup {
        /// Source lookup error.
        #[source]
        source: anyhow::Error,
    },
}

impl From<HttpClientError> for BybitHttpError {
    fn from(error: HttpClientError) -> Self {
        Self::NetworkError(error.to_string())
    }
}

impl From<String> for BybitHttpError {
    fn from(error: String) -> Self {
        Self::ValidationError(error)
    }
}

// Allow use of the `?` operator on `serde_json` results inside the HTTP
// client implementation by converting them into our typed error.
impl From<serde_json::Error> for BybitHttpError {
    fn from(error: serde_json::Error) -> Self {
        Self::JsonError(error.to_string())
    }
}

impl From<BybitErrorResponse> for BybitHttpError {
    fn from(error: BybitErrorResponse) -> Self {
        Self::BybitError {
            error_code: error.ret_code,
            message: error.ret_msg,
        }
    }
}

#[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
pub(crate) fn is_bybit_ambiguous_order_error_code(code: i64) -> bool {
    matches!(
        code,
        10000 | 10006 | 10016 | 10019 | 10429 | 170001 | 170007 | 170032 | 20006 | 500000
    )
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_bybit_build_error_display() {
        let error = BybitBuildError::MissingSymbol;
        assert_eq!(error.to_string(), "Missing required symbol");

        let error = BybitBuildError::InvalidLimit;
        assert_eq!(
            error.to_string(),
            "Invalid limit: must be between 1 and 1000"
        );

        let error = BybitBuildError::InvalidTimeRange {
            start: 100,
            end: 50,
        };
        assert_eq!(
            error.to_string(),
            "Invalid time range: start (100) must be less than end (50)"
        );
    }

    #[rstest]
    fn test_bybit_http_error_from_error_response() {
        let error_response = BybitErrorResponse {
            ret_code: 10001,
            ret_msg: "Parameter error".to_string(),
            ret_ext_info: None,
        };

        let http_error: BybitHttpError = error_response.into();
        assert_eq!(http_error.to_string(), "Bybit error 10001: Parameter error");
    }

    #[rstest]
    fn test_bybit_http_error_from_json_error() {
        let json_err = serde_json::from_str::<BybitErrorResponse>("invalid json").unwrap_err();
        let http_error: BybitHttpError = json_err.into();
        assert!(http_error.to_string().contains("JSON error"));
    }

    #[rstest]
    fn test_bybit_http_error_from_string() {
        let error_msg = "Invalid parameter value".to_string();
        let http_error: BybitHttpError = error_msg.into();
        assert_eq!(
            http_error.to_string(),
            "Parameter validation error: Invalid parameter value"
        );
    }

    #[rstest]
    #[case(10000, true)]
    #[case(10016, true)]
    #[case(10019, true)]
    #[case(170001, true)]
    #[case(170007, true)]
    #[case(170032, true)]
    #[case(20006, true)]
    #[case(500000, true)]
    #[case(429, false)]
    #[case(10006, true)]
    #[case(10403, false)]
    #[case(10429, true)]
    #[case(170005, false)]
    #[case(170222, false)]
    #[case(20003, false)]
    #[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
    fn test_order_error_ambiguity(#[case] code: i64, #[case] expected: bool) {
        assert_eq!(is_bybit_ambiguous_order_error_code(code), expected);
    }

    #[rstest]
    fn test_unexpected_status_error() {
        let error = BybitHttpError::UnexpectedStatus {
            status: 502,
            body: "Server error".to_string(),
        };
        assert_eq!(
            error.to_string(),
            "Unexpected HTTP status code 502: Server error"
        );
    }

    #[rstest]
    fn test_bybit_submit_order_error_display() {
        let missing_order_id = BybitSubmitOrderError::MissingOrderId;
        let rejected = BybitSubmitOrderError::Rejected {
            reason: "EC_PostOnlyWillTakeLiquidity".to_string(),
        };
        let post_submit_lookup = BybitSubmitOrderError::PostSubmitLookup {
            source: anyhow::anyhow!("No order returned after submission"),
        };

        assert_eq!(missing_order_id.to_string(), "No order_id in response");
        assert_eq!(
            rejected.to_string(),
            "Order rejected: EC_PostOnlyWillTakeLiquidity"
        );
        assert_eq!(
            post_submit_lookup.to_string(),
            "Order lookup failed after submission: No order returned after submission"
        );
    }
}
