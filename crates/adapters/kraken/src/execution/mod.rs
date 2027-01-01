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

//! Live execution client implementations for the Kraken adapter.
//!
//! This module provides separate execution clients for Kraken Spot and Futures markets:
//!
//! - [`KrakenSpotExecutionClient`] - For Spot markets using WebSocket v2
//! - [`KrakenFuturesExecutionClient`] - For Futures markets
//!
//! # Supported Operations
//!
//! ## Common
//! - Order submission (market, limit, stop)
//! - Order modification
//! - Order cancellation (single, batch, cancel-all)
//! - Account state and balance queries
//!
//! ## Futures Only
//! - Position management

mod futures;
mod spot;

pub use futures::KrakenFuturesExecutionClient;
use nautilus_common::{cache::Cache, messages::execution::GenerateOrderStatusReport};
use nautilus_core::UnixNanos;
use nautilus_live::execution::failure::CommandFailure;
use nautilus_model::{
    identifiers::VenueOrderId,
    orders::{Order, OrderAny},
    reports::OrderStatusReport,
};
pub use spot::KrakenSpotExecutionClient;

use crate::{
    common::{enums::KrakenApiResult, parse::parse_venue_order_id},
    http::{
        coverage::ReportCoverage,
        error::{
            KrakenBatchOrderError, KrakenHttpError, KrakenModifyOrderError, KrakenSubmitOrderError,
        },
        futures::client::{
            FuturesBatchSubmitItem, is_futures_batch_error_rejection, is_futures_submit_rejection,
        },
        spot::models::SpotBatchOrderResponse,
    },
};

/// The cached order a single-order status command names, by its client order ID or else through
/// the venue order ID index.
fn cached_order_for_status_command(
    cache: &Cache,
    cmd: &GenerateOrderStatusReport,
) -> Option<OrderAny> {
    if let Some(client_order_id) = cmd.client_order_id {
        return cache.order(&client_order_id).map(|o| o.clone());
    }

    let venue_order_id = cmd.venue_order_id?;
    let client_order_id = *cache.client_order_id(&venue_order_id)?;
    cache.order(&client_order_id).map(|o| o.clone())
}

/// Answers a single-order lookup that found no report of `order`: absent only when the read rules
/// the order out, else an error so reconciliation defers rather than resolving an order the read
/// may have missed.
fn absent_unless_unread(
    coverage: &ReportCoverage,
    venue_order_id: Option<VenueOrderId>,
    placed_from: Option<UnixNanos>,
    order: &str,
) -> anyhow::Result<Option<OrderStatusReport>> {
    if coverage.rules_out(venue_order_id, placed_from) {
        return Ok(None);
    }

    anyhow::bail!(
        "No report for order {order} in an order read that does not rule it out; deferring rather \
         than reporting it missing"
    )
}

/// Names the order a status command asks about: its client order ID, else its venue order ID.
fn status_command_label(
    cmd: &GenerateOrderStatusReport,
    venue_order_id: Option<VenueOrderId>,
) -> String {
    match (cmd.client_order_id, venue_order_id) {
        (Some(client_order_id), _) => client_order_id.to_string(),
        (None, Some(venue_order_id)) => venue_order_id.to_string(),
        (None, None) => "with neither ID".to_string(),
    }
}

/// The earliest time an order can carry at the venue: its creation, or its acceptance when the
/// engine adopted it from a venue report after the venue had placed it.
fn earliest_venue_time(order: &OrderAny) -> UnixNanos {
    let created = order.ts_init();
    order
        .ts_accepted()
        .map_or(created, |accepted| accepted.min(created))
}

fn command_failure_from_submit_error(error: &anyhow::Error) -> CommandFailure {
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<KrakenSubmitOrderError>() {
            return match error {
                KrakenSubmitOrderError::Rejected { reason } => {
                    CommandFailure::venue_rejected(reason)
                }
                KrakenSubmitOrderError::MissingStatus
                | KrakenSubmitOrderError::UnknownStatus { .. }
                | KrakenSubmitOrderError::MissingOrderId { .. }
                | KrakenSubmitOrderError::InvalidOrderId { .. }
                | KrakenSubmitOrderError::PostSubmitLookup { .. } => {
                    CommandFailure::ambiguous(error.to_string())
                }
            };
        }
    }

    command_failure_from_order_error(error, true)
}

fn command_failure_from_modify_error(error: &anyhow::Error) -> CommandFailure {
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<KrakenModifyOrderError>() {
            return match error {
                KrakenModifyOrderError::Rejected { reason } => {
                    CommandFailure::venue_rejected(reason)
                }
                KrakenModifyOrderError::UnknownStatus { .. }
                | KrakenModifyOrderError::MissingOrderId
                | KrakenModifyOrderError::InvalidOrderId { .. } => {
                    CommandFailure::ambiguous(error.to_string())
                }
            };
        }
    }

    command_failure_from_order_error(error, true)
}

fn command_failure_from_spot_batch_error(error: &anyhow::Error) -> CommandFailure {
    command_failure_from_batch_error(error, true)
}

fn command_failure_from_futures_batch_error(error: &anyhow::Error) -> CommandFailure {
    if let Some(KrakenHttpError::ApiError(codes)) = error.downcast_ref()
        && !codes.is_empty()
        && codes
            .iter()
            .all(|code| is_futures_batch_error_rejection(code))
    {
        return CommandFailure::venue_rejected(format_api_errors(codes));
    }

    command_failure_from_batch_error(error, false)
}

fn command_failure_from_batch_error(
    error: &anyhow::Error,
    whole_order_rejection: bool,
) -> CommandFailure {
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<KrakenBatchOrderError>() {
            return match error {
                KrakenBatchOrderError::Validation { .. } | KrakenBatchOrderError::NotAttempted => {
                    CommandFailure::not_sent(error.to_string())
                }
                KrakenBatchOrderError::ResponseCount { .. }
                | KrakenBatchOrderError::MissingResponse { .. }
                | KrakenBatchOrderError::DuplicateResponse { .. } => {
                    CommandFailure::ambiguous(error.to_string())
                }
            };
        }
    }

    command_failure_from_order_error(error, whole_order_rejection)
}

fn command_failure_from_order_error(
    error: &anyhow::Error,
    order_api_rejection: bool,
) -> CommandFailure {
    let reason = error.to_string();

    for cause in error.chain() {
        let Some(error) = cause.downcast_ref::<KrakenHttpError>() else {
            continue;
        };

        return match error {
            KrakenHttpError::RequestNotStarted(_) | KrakenHttpError::MissingCredentials => {
                CommandFailure::not_sent(reason)
            }
            KrakenHttpError::ApiError(errors)
                if order_api_rejection && contains_spot_order_rejection(errors) =>
            {
                CommandFailure::venue_rejected(format_api_errors(errors))
            }
            KrakenHttpError::NetworkError(_)
            | KrakenHttpError::ApiError(_)
            | KrakenHttpError::ParseError(_)
            | KrakenHttpError::AuthenticationError(_) => CommandFailure::ambiguous(reason),
        };
    }

    CommandFailure::not_sent(reason)
}

/// The venue order ID a spot batch item places its order under, or the failure the item reports.
/// A `txid` that cannot be represented leaves the outcome ambiguous, as a submit response does.
fn command_failure_from_spot_batch_item(
    item: SpotBatchOrderResponse,
) -> Result<VenueOrderId, CommandFailure> {
    match (item.txid, item.error) {
        (Some(txid), None) => parse_venue_order_id(&txid, "spot batch submit response")
            .map_err(|e| CommandFailure::ambiguous(format!("{e:#}"))),
        (None, Some(reason)) => Err(CommandFailure::venue_rejected(reason)),
        (Some(_), Some(_)) => Err(CommandFailure::ambiguous(
            "Batch item response contained both a transaction ID and an error",
        )),
        (None, None) => Err(CommandFailure::ambiguous(
            "Batch item response had no transaction ID or error",
        )),
    }
}

fn command_failure_from_futures_batch_item(
    item: FuturesBatchSubmitItem,
) -> Result<(), CommandFailure> {
    // A rejected order cannot take a fill, so a refusal beside an execution stays ambiguous
    let refused = !item.status.has_execution() && is_futures_submit_rejection(&item.status.status);
    let status = item.status.status;

    if item.result != KrakenApiResult::Success {
        return if refused {
            Err(CommandFailure::venue_rejected(status))
        } else {
            Err(CommandFailure::ambiguous(format!(
                "Batch response reported an error with item status: {status}"
            )))
        };
    }

    match status.as_str() {
        "placed" | "filled" => Ok(()),
        reason if refused => Err(CommandFailure::venue_rejected(reason)),
        "" => Err(CommandFailure::ambiguous("Empty batch item status")),
        reason => Err(CommandFailure::ambiguous(format!(
            "Unknown batch item status: {reason}"
        ))),
    }
}

fn command_failure_from_cancel_error(error: KrakenHttpError) -> CommandFailure {
    match error {
        KrakenHttpError::RequestNotStarted(message) => CommandFailure::not_sent(message),
        KrakenHttpError::MissingCredentials => CommandFailure::not_sent("Missing credentials"),
        KrakenHttpError::NetworkError(message)
        | KrakenHttpError::ParseError(message)
        | KrakenHttpError::AuthenticationError(message) => CommandFailure::ambiguous(message),
        KrakenHttpError::ApiError(message) => {
            CommandFailure::ambiguous(format_cancel_api_errors(&message))
        }
    }
}

fn command_failure_from_spot_cancel_error(error: KrakenHttpError) -> CommandFailure {
    match error {
        KrakenHttpError::ApiError(message) if contains_spot_cancel_rejection(&message) => {
            CommandFailure::venue_rejected(format_cancel_api_errors(&message))
        }
        KrakenHttpError::ApiError(message) => {
            CommandFailure::ambiguous(format_cancel_api_errors(&message))
        }
        other => command_failure_from_cancel_error(other),
    }
}

fn contains_spot_order_rejection(errors: &[String]) -> bool {
    errors.iter().any(|e| e.trim_start().starts_with("EOrder:"))
}

fn contains_spot_cancel_rejection(errors: &[String]) -> bool {
    contains_spot_order_rejection(errors)
}

fn format_api_errors(errors: &[String]) -> String {
    if errors.is_empty() {
        "unknown error (empty error list)".to_string()
    } else {
        errors.join(", ")
    }
}

fn format_cancel_api_errors(errors: &[String]) -> String {
    format_api_errors(errors)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::http::futures::models::FuturesSendStatus;

    #[rstest]
    #[case::missing_credentials(
        KrakenHttpError::MissingCredentials,
        CommandFailure::NotSent("Missing credentials".to_string())
    )]
    #[case::local_authentication(
        KrakenHttpError::RequestNotStarted("Failed to sign request".to_string()),
        CommandFailure::NotSent("Failed to sign request".to_string())
    )]
    #[case::http_authentication(
        KrakenHttpError::AuthenticationError("HTTP error 401: Unauthorized".to_string()),
        CommandFailure::Ambiguous("HTTP error 401: Unauthorized".to_string())
    )]
    fn test_cancel_failure_preserves_authentication_phase(
        #[case] error: KrakenHttpError,
        #[case] expected: CommandFailure,
        #[values(false, true)] spot: bool,
    ) {
        let actual = if spot {
            command_failure_from_spot_cancel_error(error)
        } else {
            command_failure_from_cancel_error(error)
        };

        assert_eq!(actual, expected);
    }

    /// The venue has acted on a response carrying a malformed order ID, so neither command may read
    /// as not sent: that would reject a live order or deny an applied edit.
    #[rstest]
    fn test_invalid_order_id_in_a_command_response_is_ambiguous() {
        let submit = anyhow::Error::new(KrakenSubmitOrderError::InvalidOrderId {
            detail: "Invalid order_id '' in Kraken spot submit response".to_string(),
        });

        let modify = anyhow::Error::new(KrakenModifyOrderError::InvalidOrderId {
            detail: "Invalid order_id '' in Kraken futures edit response".to_string(),
        });

        assert_eq!(
            command_failure_from_submit_error(&submit),
            CommandFailure::Ambiguous(
                "Invalid order_id '' in Kraken spot submit response".to_string()
            )
        );
        assert_eq!(
            command_failure_from_modify_error(&modify),
            CommandFailure::Ambiguous(
                "Invalid order_id '' in Kraken futures edit response".to_string()
            )
        );
    }

    #[rstest]
    fn test_post_submit_phase_overrides_nested_not_sent_error() {
        let error = anyhow::Error::new(KrakenSubmitOrderError::PostSubmitLookup {
            source: KrakenHttpError::RequestNotStarted("lookup was not sent".to_string()).into(),
        });

        assert_eq!(
            command_failure_from_submit_error(&error),
            CommandFailure::Ambiguous(
                "Order lookup failed after submission: Request not started: lookup was not sent"
                    .to_string()
            )
        );
    }

    #[rstest]
    fn test_request_not_started_is_not_sent() {
        let error = anyhow::Error::new(KrakenHttpError::RequestNotStarted(
            "request encoding failed".to_string(),
        ));

        assert_eq!(
            command_failure_from_submit_error(&error),
            CommandFailure::NotSent("Request not started: request encoding failed".to_string())
        );
    }

    /// A venue `EOrder` rate-limit refusal is a rejection, not an ambiguous retry failure:
    /// Kraken definitively refused the cancel and the order remains live. The error text is
    /// retryable-class for reads, so pin the deliberate classification difference.
    #[rstest]
    fn test_spot_cancel_venue_rate_limit_refusal_is_a_rejection() {
        let error = KrakenHttpError::ApiError(vec!["EOrder:Rate limit exceeded".to_string()]);

        assert!(crate::http::error::kraken_http_should_retry(&error));
        assert_eq!(
            command_failure_from_spot_cancel_error(error),
            CommandFailure::VenueRejected("EOrder:Rate limit exceeded".to_string())
        );
    }

    /// A futures batch is rejected only on the codes that refuse the request itself. Kraken applies
    /// a batch's instructions one by one, so any other code may follow an order it placed.
    #[rstest]
    #[case::authentication(&["authenticationError"], true)]
    #[case::nonce_below_threshold(&["nonceBelowThreshold"], true)]
    #[case::nonce_duplicate(&["nonceDuplicate"], true)]
    #[case::json(&["Json Parse Error"], true)]
    #[case::two_refusals(&["authenticationError", "nonceDuplicate"], true)]
    #[case::account_inactive(&["accountInactive"], false)]
    #[case::account_verification(&["accountVerificationIncomplete"], false)]
    #[case::rate_limit(&["apiLimitExceeded"], false)]
    #[case::cancel_only(&["cancelOnly"], false)]
    #[case::terms(&["derivativesTermsNotAccepted"], false)]
    #[case::invalid_argument(&["invalidArgument"], false)]
    #[case::investor_type(&["investorTypeNotEligible"], false)]
    #[case::market_unavailable(&["marketUnavailable"], false)]
    #[case::not_found(&["notFound"], false)]
    #[case::argument_missing(&["requiredArgumentMissing"], false)]
    #[case::server_error(&["Server Error"], false)]
    #[case::unavailable(&["Unavailable"], false)]
    #[case::unknown_error(&["unknownError"], false)]
    #[case::undocumented(&["authenticationErrorV2"], false)]
    #[case::refusal_beside_a_server_error(&["authenticationError", "Server Error"], false)]
    #[case::none(&[], false)]
    fn test_futures_batch_error_rejects_only_on_a_request_refusal(
        #[case] codes: &[&str],
        #[case] rejected: bool,
    ) {
        let codes: Vec<_> = codes.iter().map(ToString::to_string).collect();
        let error = KrakenHttpError::ApiError(codes.clone());

        let expected = if rejected {
            CommandFailure::VenueRejected(codes.join(", "))
        } else {
            CommandFailure::Ambiguous(error.to_string())
        };

        assert_eq!(
            command_failure_from_futures_batch_error(&error.into()),
            expected
        );
    }

    fn futures_batch_item(result: KrakenApiResult, status: &str) -> FuturesBatchSubmitItem {
        FuturesBatchSubmitItem {
            result,
            status: FuturesSendStatus {
                order_id: None,
                order_tag: Some("0".to_string()),
                status: status.to_string(),
                order_events: None,
                cli_ord_id: None,
                received_time: None,
            },
        }
    }

    /// A futures batch item is rejected on the statuses that reject a single submission, whichever
    /// result the batch reports.
    #[rstest]
    #[case::invalid_price("invalidPrice")]
    #[case::invalid_side("invalidSide")]
    #[case::self_fill("selfFill")]
    #[case::market_suspended("marketSuspended")]
    #[case::post_would_execute("postWouldExecute")]
    fn test_futures_batch_item_rejects_its_order_on_a_refusal_status(
        #[case] status: &str,
        #[values(KrakenApiResult::Success, KrakenApiResult::Error)] result: KrakenApiResult,
    ) {
        assert_eq!(
            command_failure_from_futures_batch_item(futures_batch_item(result, status)),
            Err(CommandFailure::venue_rejected(status))
        );
    }

    /// A futures batch item whose status states neither a placement nor a refusal leaves the
    /// outcome ambiguous, and so does a placement under an error result.
    #[rstest]
    #[case::partially_filled(KrakenApiResult::Success, "partiallyFilled")]
    #[case::undocumented(KrakenApiResult::Success, "processing")]
    #[case::undocumented_with_an_error(KrakenApiResult::Error, "processing")]
    #[case::placed_with_an_error(KrakenApiResult::Error, "placed")]
    fn test_futures_batch_item_leaves_another_status_ambiguous(
        #[case] result: KrakenApiResult,
        #[case] status: &str,
    ) {
        let outcome = command_failure_from_futures_batch_item(futures_batch_item(result, status));

        assert!(
            matches!(outcome, Err(CommandFailure::Ambiguous(_))),
            "{outcome:?}"
        );
    }

    /// A refusal status beside an execution leaves the outcome ambiguous, since a rejected order
    /// could not take the fill, while a placement beside one confirms the order.
    #[rstest]
    fn test_futures_batch_item_leaves_a_refusal_after_an_execution_ambiguous() {
        let executed = |result, status| {
            let mut item = futures_batch_item(result, status);
            item.status.order_events = serde_json::from_value(serde_json::json!([
                {"type": "EXECUTION", "executionId": "e1ec9f63", "price": 7244.5, "amount": 10},
                {"type": "REJECT", "uid": "61ca5732"},
            ]))
            .unwrap();
            command_failure_from_futures_batch_item(item)
        };

        for result in [KrakenApiResult::Success, KrakenApiResult::Error] {
            let outcome = executed(result, "selfFill");
            assert!(
                matches!(outcome, Err(CommandFailure::Ambiguous(_))),
                "{outcome:?}"
            );
        }

        assert_eq!(executed(KrakenApiResult::Success, "placed"), Ok(()));
    }

    /// How a spot batch item settles its order.
    #[derive(Debug, PartialEq)]
    enum BatchItemOutcome {
        Placed(VenueOrderId),
        Rejected,
        Ambiguous,
    }

    /// A spot batch item places its order only under a `txid` that can be represented and rejects
    /// it only on an error alone. Any other item leaves the outcome ambiguous.
    #[rstest]
    #[case::txid(
        Some("65LRD3-AHGRA-YAH8E5"),
        None,
        BatchItemOutcome::Placed(VenueOrderId::from("65LRD3-AHGRA-YAH8E5"))
    )]
    #[case::empty_txid(Some(""), None, BatchItemOutcome::Ambiguous)]
    #[case::blank_txid(Some(" "), None, BatchItemOutcome::Ambiguous)]
    #[case::non_ascii_txid(Some("65LRD3-AHGRA-YAH8E\u{c9}"), None, BatchItemOutcome::Ambiguous)]
    #[case::error(None, Some("EOrder:Insufficient funds"), BatchItemOutcome::Rejected)]
    #[case::txid_and_error(
        Some("65LRD3-AHGRA-YAH8E5"),
        Some("EOrder:Insufficient funds"),
        BatchItemOutcome::Ambiguous
    )]
    #[case::neither(None, None, BatchItemOutcome::Ambiguous)]
    fn test_spot_batch_item_places_its_order_only_under_a_valid_txid(
        #[case] txid: Option<&str>,
        #[case] error: Option<&str>,
        #[case] expected: BatchItemOutcome,
    ) {
        let item = SpotBatchOrderResponse {
            descr: None,
            error: error.map(str::to_string),
            txid: txid.map(str::to_string),
        };

        let outcome = match command_failure_from_spot_batch_item(item) {
            Ok(venue_order_id) => BatchItemOutcome::Placed(venue_order_id),
            Err(CommandFailure::VenueRejected(_)) => BatchItemOutcome::Rejected,
            Err(CommandFailure::Ambiguous(_)) => BatchItemOutcome::Ambiguous,
            Err(failure) => panic!("unexpected failure {failure:?}"),
        };

        assert_eq!(outcome, expected);
    }
}
