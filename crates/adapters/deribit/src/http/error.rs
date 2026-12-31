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

//! Deribit HTTP client error types.

use std::time::Duration;

use nautilus_network::retry::RetryError;
use thiserror::Error;

use crate::common::consts::should_retry_error_code;

/// Represents HTTP client errors for the Deribit adapter.
#[derive(Clone, Debug, Error)]
pub enum DeribitHttpError {
    /// Missing API credentials
    #[error("Missing API credentials")]
    MissingCredentials,
    /// Deribit-specific error with code and message.
    ///
    /// `retry_after` is the longer of `data.wait` and `Retry-After`, when either is present.
    #[error("Deribit error {error_code}: {message}")]
    DeribitError {
        error_code: i64,
        message: String,
        retry_after: Option<Duration>,
    },
    /// JSON serialization/deserialization error
    #[error("JSON error: {0}")]
    JsonError(String),
    /// Input validation error
    #[error("Validation error: {0}")]
    ValidationError(String),
    /// Network-related error
    #[error("Network error: {0}")]
    NetworkError(String),
    /// Request timeout that the retry manager does not produce.
    #[error("Timeout: {0}")]
    Timeout(String),
    /// Request canceled
    #[error("Canceled: {0}")]
    Canceled(String),
    /// One attempt exceeded its configured timeout. The operation may be retried.
    #[error("Timed out after {timeout_ms}ms")]
    OperationTimeout {
        /// Configured per-attempt timeout in milliseconds.
        timeout_ms: u64,
    },
    /// The retry budget ended. This is not a transport failure and is not retried.
    #[error("Retry budget exceeded: {0}")]
    RetryBudgetExceeded(String),
    /// Unexpected HTTP status.
    ///
    /// `retry_after` is set when the response carries a valid `Retry-After` header.
    #[error("Unexpected status {status}: {body}")]
    UnexpectedStatus {
        status: u16,
        body: String,
        retry_after: Option<Duration>,
    },
}

impl From<serde_json::Error> for DeribitHttpError {
    fn from(error: serde_json::Error) -> Self {
        Self::JsonError(error.to_string())
    }
}

impl From<anyhow::Error> for DeribitHttpError {
    fn from(error: anyhow::Error) -> Self {
        Self::NetworkError(error.to_string())
    }
}

impl DeribitHttpError {
    /// Returns whether this error is retryable.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::NetworkError(_) | Self::OperationTimeout { .. } => true,
            Self::UnexpectedStatus { status, .. } => Self::retryable_status(*status),
            Self::DeribitError { error_code, .. } => should_retry_error_code(*error_code),
            _ => false,
        }
    }

    pub(crate) const fn retryable_status(status: u16) -> bool {
        status == 429 || status >= 500
    }

    /// Returns the venue-requested minimum retry delay, when the response supplied one.
    #[must_use]
    pub const fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::DeribitError { retry_after, .. } | Self::UnexpectedStatus { retry_after, .. } => {
                *retry_after
            }
            _ => None,
        }
    }

    pub(crate) fn from_retry_error(error: RetryError) -> Self {
        match error {
            RetryError::Canceled => {
                Self::Canceled("Adapter disconnecting or shutting down".to_string())
            }
            RetryError::OperationTimeout { timeout_ms } => Self::OperationTimeout { timeout_ms },
            RetryError::InvalidConfiguration { message } => Self::ValidationError(message),
            error @ RetryError::ElapsedBudgetExceeded { .. } => {
                Self::RetryBudgetExceeded(error.to_string())
            }
        }
    }

    pub(crate) fn apply_retry_after(mut self, header_delay: Option<Duration>) -> Self {
        let delay = longer_delay(self.retry_after(), header_delay);

        match &mut self {
            Self::DeribitError { retry_after, .. } | Self::UnexpectedStatus { retry_after, .. } => {
                *retry_after = delay;
            }
            _ => {}
        }

        self
    }

    /// Maps a JSON-RPC error to the appropriate error variant.
    ///
    /// Standard JSON-RPC error codes (-32xxx) are mapped to `ValidationError`,
    /// while Deribit-specific error codes are mapped to `DeribitError`.
    ///
    /// # Arguments
    ///
    /// * `error_code` - The JSON-RPC error code
    /// * `message` - The error message
    /// * `data` - Optional additional error data
    pub fn from_jsonrpc_error(
        error_code: i64,
        message: String,
        data: Option<&serde_json::Value>,
    ) -> Self {
        match error_code {
            // JSON-RPC 2.0 standard error codes
            -32700 => Self::ValidationError(format!("Parse error: {message}")),
            -32600 => Self::ValidationError(format!("Invalid request: {message}")),
            -32601 => Self::ValidationError(format!("Method not found: {message}")),
            -32602 => {
                // Try to extract parameter details from data field
                let detail = data
                    .and_then(|d| d.as_object())
                    .and_then(|obj| {
                        let param = obj.get("param")?.as_str()?;
                        let reason = obj.get("reason")?.as_str()?;
                        Some(format!(" (parameter '{param}': {reason})"))
                    })
                    .unwrap_or_default();

                Self::ValidationError(format!("Invalid params: {message}{detail}"))
            }
            -32603 => Self::ValidationError(format!("Internal error: {message}")),
            // All other error codes are Deribit-specific
            _ => Self::DeribitError {
                error_code,
                message,
                retry_after: documented_wait(data),
            },
        }
    }
}

fn longer_delay(left: Option<Duration>, right: Option<Duration>) -> Option<Duration> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(delay), None) | (None, Some(delay)) => Some(delay),
        (None, None) => None,
    }
}

/// Reads `data.wait` seconds. A missing, zero, or non-numeric value is not a hint.
///
/// <https://docs.deribit.com/articles/errors.md>
fn documented_wait(data: Option<&serde_json::Value>) -> Option<Duration> {
    let wait = data?.get("wait")?;
    if let Some(seconds) = wait.as_u64() {
        return (seconds > 0).then_some(Duration::from_secs(seconds));
    }

    let Some(seconds) = wait.as_f64() else {
        log::warn!("Ignoring invalid Deribit error data.wait={wait}");
        return None;
    };

    if !seconds.is_finite() || seconds <= 0.0 {
        log::warn!("Ignoring invalid Deribit error data.wait={wait}");
        return None;
    }

    Duration::try_from_secs_f64(seconds).ok()
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(DeribitHttpError::MissingCredentials, "Missing API credentials")]
    #[case(DeribitHttpError::DeribitError { error_code: 10004, message: "bad".to_string(), retry_after: None }, "Deribit error 10004: bad")]
    #[case(DeribitHttpError::JsonError("bad".to_string()), "JSON error: bad")]
    #[case(DeribitHttpError::ValidationError("bad".to_string()), "Validation error: bad")]
    #[case(DeribitHttpError::NetworkError("offline".to_string()), "Network error: offline")]
    #[case(DeribitHttpError::Timeout("slow".to_string()), "Timeout: slow")]
    #[case(DeribitHttpError::Canceled("stop".to_string()), "Canceled: stop")]
    #[case(DeribitHttpError::OperationTimeout { timeout_ms: 25 }, "Timed out after 25ms")]
    #[case(DeribitHttpError::RetryBudgetExceeded("budget".to_string()), "Retry budget exceeded: budget")]
    #[case(DeribitHttpError::UnexpectedStatus { status: 418, body: "teapot".to_string(), retry_after: None }, "Unexpected status 418: teapot")]
    fn test_display(#[case] error: DeribitHttpError, #[case] expected: &str) {
        assert_eq!(error.to_string(), expected);
        assert!(std::error::Error::source(&error).is_none());
    }

    #[rstest]
    #[case(DeribitHttpError::NetworkError("timeout".to_string()), true)]
    #[case(DeribitHttpError::Timeout("read".to_string()), false)]
    #[case(DeribitHttpError::UnexpectedStatus { status: 500, body: String::new(), retry_after: None }, true)]
    #[case(DeribitHttpError::UnexpectedStatus { status: 502, body: String::new(), retry_after: None }, true)]
    #[case(DeribitHttpError::UnexpectedStatus { status: 429, body: String::new(), retry_after: None }, true)]
    #[case(DeribitHttpError::UnexpectedStatus { status: 403, body: String::new(), retry_after: None }, false)]
    #[case(DeribitHttpError::DeribitError { error_code: 10028, message: String::new(), retry_after: None }, true)]
    #[case(DeribitHttpError::DeribitError { error_code: 13888, message: String::new(), retry_after: None }, true)]
    #[case(DeribitHttpError::DeribitError { error_code: -32600, message: String::new(), retry_after: None }, false)]
    #[case(DeribitHttpError::JsonError("bad".to_string()), false)]
    #[case(DeribitHttpError::ValidationError("bad".to_string()), false)]
    #[case(DeribitHttpError::MissingCredentials, false)]
    #[case(DeribitHttpError::Canceled("shutdown".to_string()), false)]
    #[case(DeribitHttpError::OperationTimeout { timeout_ms: 25 }, true)]
    #[case(DeribitHttpError::RetryBudgetExceeded("budget".to_string()), false)]
    fn test_is_retryable(#[case] error: DeribitHttpError, #[case] expected: bool) {
        assert_eq!(error.is_retryable(), expected);
    }

    #[rstest]
    fn test_from_retry_error_keeps_control_reasons() {
        use nautilus_network::retry::RetryError;

        assert!(matches!(
            DeribitHttpError::from_retry_error(RetryError::Canceled),
            DeribitHttpError::Canceled(_)
        ));
        assert!(matches!(
            DeribitHttpError::from_retry_error(RetryError::OperationTimeout { timeout_ms: 10 }),
            DeribitHttpError::OperationTimeout { timeout_ms: 10 }
        ));
        assert!(matches!(
            DeribitHttpError::from_retry_error(RetryError::InvalidConfiguration {
                message: "bad".to_string(),
            }),
            DeribitHttpError::ValidationError(_)
        ));
        assert!(matches!(
            DeribitHttpError::from_retry_error(RetryError::ElapsedBudgetExceeded {
                attempt: 1,
                max_attempts: 1,
                last_error: None,
            }),
            DeribitHttpError::RetryBudgetExceeded(_)
        ));
    }

    #[rstest]
    fn test_jsonrpc_wait_and_header_use_the_longer_delay() {
        let waited = DeribitHttpError::from_jsonrpc_error(
            10028,
            "too_many_requests".to_string(),
            Some(&serde_json::json!({"wait": 2})),
        );
        let fractional = DeribitHttpError::from_jsonrpc_error(
            10028,
            "too_many_requests".to_string(),
            Some(&serde_json::json!({"wait": 1.5})),
        );
        let zero = DeribitHttpError::from_jsonrpc_error(
            10028,
            "too_many_requests".to_string(),
            Some(&serde_json::json!({"wait": 0})),
        );
        let invalid = DeribitHttpError::from_jsonrpc_error(
            10028,
            "too_many_requests".to_string(),
            Some(&serde_json::json!({"wait": "2"})),
        );
        let merged = waited
            .clone()
            .apply_retry_after(Some(Duration::from_secs(1)));
        let header_only =
            DeribitHttpError::from_jsonrpc_error(10028, "too_many_requests".to_string(), None)
                .apply_retry_after(Some(Duration::from_secs(3)));

        assert_eq!(waited.retry_after(), Some(Duration::from_secs(2)));
        assert_eq!(fractional.retry_after(), Some(Duration::from_secs_f64(1.5)));
        assert_eq!(zero.retry_after(), None);
        assert_eq!(invalid.retry_after(), None);
        assert_eq!(merged.retry_after(), Some(Duration::from_secs(2)));
        assert_eq!(header_only.retry_after(), Some(Duration::from_secs(3)));
    }
}
