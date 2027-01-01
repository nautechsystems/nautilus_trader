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

//! Shared types for the Polymarket execution module.

use nautilus_core::{UUID4, UnixNanos};
use nautilus_live::execution::failure::CommandFailure;
use nautilus_model::{
    enums::{OrderSide, TimeInForce},
    identifiers::VenueOrderId,
    orders::OrderAny,
    types::{Price, Quantity},
};

use crate::{
    common::enums::PolymarketOrderType,
    http::{error::Error, models::PolymarketOrder},
    signing::eip712::OrderSigningContext,
};

/// Classifies a state-changing order command HTTP failure at the execution boundary.
pub(crate) fn classify_http_command_failure(error: &Error) -> CommandFailure {
    if error.is_submit_outcome_unknown() {
        CommandFailure::ambiguous(error.strategy_reason())
    } else if matches!(
        error,
        Error::BurstExceeded { .. } | Error::UrlParse(_) | Error::NotSent(_)
    ) {
        CommandFailure::not_sent(error.strategy_reason())
    } else {
        CommandFailure::venue_rejected(error.strategy_reason())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LimitOrderSubmitRequest {
    pub(crate) token_id: String,
    pub(crate) side: OrderSide,
    pub(crate) price: Price,
    pub(crate) quantity: Quantity,
    pub(crate) quote_quantity: bool,
    pub(crate) time_in_force: TimeInForce,
    pub(crate) post_only: bool,
    pub(crate) signing_context: OrderSigningContext,
    pub(crate) expire_time: Option<UnixNanos>,
    pub(crate) tick_decimals: u32,
    pub(crate) size_precision: u8,
}

#[derive(Clone, Debug)]
pub(crate) struct SignedLimitOrderSubmission {
    pub(crate) order: PolymarketOrder,
    pub(crate) order_type: PolymarketOrderType,
    pub(crate) post_only: bool,
    pub(crate) expected_venue_order_id: VenueOrderId,
    pub(crate) expected_base_qty: Quantity,
}

#[derive(Debug)]
pub(crate) struct BatchLimitOrderContext {
    pub(crate) order: OrderAny,
    pub(crate) size_precision: u8,
    pub(crate) price_precision: u8,
    pub(crate) command_id: Option<UUID4>,
}

#[cfg(test)]
mod tests {
    use nautilus_live::execution::failure::CommandFailure;
    use rstest::rstest;

    use super::classify_http_command_failure;
    use crate::http::error::Error;

    #[rstest]
    fn test_classify_425_and_headerless_429_as_ambiguous() {
        assert_eq!(
            classify_http_command_failure(&Error::http(425, "too early")),
            CommandFailure::ambiguous("too early")
        );
        assert_eq!(
            classify_http_command_failure(&Error::rate_limit("/orders", 10, Some(1_000))),
            CommandFailure::ambiguous("rate limit exceeded")
        );
        assert_eq!(
            classify_http_command_failure(&Error::Timeout),
            CommandFailure::ambiguous("timeout")
        );
    }

    #[rstest]
    fn test_classify_definitive_venue_errors_as_rejected() {
        assert_eq!(
            classify_http_command_failure(&Error::bad_request("invalid signature")),
            CommandFailure::venue_rejected("bad request: invalid signature")
        );
        assert_eq!(
            classify_http_command_failure(&Error::rate_limit_response(
                "/orders",
                1,
                None,
                "max rate exceeded",
                true,
            )),
            CommandFailure::venue_rejected("max rate exceeded")
        );
    }

    #[rstest]
    #[case::burst_exceeded(Error::BurstExceeded {
        endpoint: "/orders",
        token_cost: 100,
        tier: "legacy".to_string(),
        bucket: "order".to_string(),
        burst: 10,
    })]
    #[case::not_sent(Error::not_sent("/order order rate-limit wait exceeds the budget"))]
    fn test_classify_local_failure_is_not_sent(#[case] error: Error) {
        assert!(matches!(
            classify_http_command_failure(&error),
            CommandFailure::NotSent(_)
        ));
    }
}
