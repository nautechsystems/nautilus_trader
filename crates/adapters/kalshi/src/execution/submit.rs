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

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use anyhow::Context;
use nautilus_core::{Params, UUID4, UnixNanos, correctness::check_valid_string_ascii};
use nautilus_live::{ExecutionEventEmitter, execution::failure::CommandFailure};
use nautilus_model::{
    enums::{OrderSide, OrderStatus, OrderType, TimeInForce},
    events::OrderDeniedReason,
    identifiers::VenueOrderId,
    instruments::BinaryOption,
    orders::{Order, OrderAny},
};
use rust_decimal::Decimal;
use serde::{
    Deserializer,
    de::{MapAccess, SeqAccess, Visitor},
};
use serde_json::value::RawValue;
use tokio_util::sync::CancellationToken;

use super::{account, context::PrivateState, stream::PrivateStreamCommand};
use crate::{
    common::parse::KalshiPriceGrid,
    http::{
        client::KalshiHttpClient,
        error::KalshiHttpError,
        models::{
            BookSide, CreateOrderResponse, Field, FixedPoint, PriceRange, SelfTradePrevention,
            TimeInForce as VenueTimeInForce, VenueError,
        },
        parse::decode_response,
        query::CreateOrderRequest,
    },
    websocket::client::KalshiWebSocketClient,
};

const KALSHI_SUPPORTED_ORDER_TYPES: &[OrderType] = &[OrderType::Limit];

pub(super) struct Submission {
    pub(super) command_id: UUID4,
    pub(super) order: OrderAny,
    pub(super) position_qty: Option<Decimal>,
    pub(super) definition: BinaryOption,
    pub(super) request: CreateOrderRequest,
    pub(super) http: KalshiHttpClient,
    pub(super) state: Arc<Mutex<PrivateState>>,
    pub(super) emitter: ExecutionEventEmitter,
    pub(super) ready: Arc<AtomicBool>,
    pub(super) ws_client: KalshiWebSocketClient,
    pub(super) epoch: (u64, u64),
    pub(super) refresh: tokio::sync::mpsc::UnboundedSender<PrivateStreamCommand>,
    pub(super) session: String,
    pub(super) cancellation: CancellationToken,
}

impl Submission {
    pub(super) async fn run(mut self) {
        let prepared = if self.cancellation.is_cancelled() {
            Err(anyhow::anyhow!(
                "Kalshi submission canceled before dispatch"
            ))
        } else {
            prepare(&self.order, &self.definition, &self.request)
        };

        let state = Arc::clone(&self.state);
        let admission = prepared.and_then(|hold| {
            let mut state = state.lock().expect("private state lock is not poisoned");
            self.admit(&mut state, hold)?;
            state.record_single_create(&self.order, &self.request);
            Ok(())
        });

        if let Err(e) = admission {
            let reason = OrderDeniedReason::ValidationFailed {
                detail: e.to_string(),
            };

            self.deny(&reason.to_string());
            return;
        }

        let session = self.order.is_reduce_only().then(|| self.session.clone());
        self.http = transport(
            &self.http,
            &self.state,
            &self.ws_client,
            &self.cancellation,
            Some(self.epoch),
            session,
        );
        let (result, body) = match self.http.submit_order(&self.request).await {
            Ok(response) => {
                let body = response.body.clone();
                (decode_response(response), Some(body))
            }
            Err(e) => (Err(e), None),
        };

        self.resolve_outcome(result, Some(SingleCreateBody(body.as_deref())));
    }

    pub(super) fn admit(&mut self, state: &mut PrivateState, hold: Decimal) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.ws_client.connection_epoch() == Some(self.epoch),
            "Kalshi submission requires an active execution connection"
        );
        anyhow::ensure!(
            !state
                .barrier
                .lock()
                .expect("settlement barrier lock")
                .is_blocked(),
            "Kalshi submission is blocked by settlement authority"
        );
        // Reduce-only capacity reads recovered positions and the cached strategy position
        anyhow::ensure!(
            !self.order.is_reduce_only()
                || self.ready.load(Ordering::Acquire)
                    && state.batches_blocking_admission.is_empty()
                    && state.session == self.session
                    && state.epoch == Some(self.epoch),
            "Kalshi submission requires current-session readiness"
        );
        expiry(
            &self.order,
            nautilus_core::time::get_atomic_clock_realtime().get_time_ns(),
        )?;
        state.submit(
            &mut self.order,
            hold,
            self.position_qty,
            &self.emitter,
            Some(self.command_id),
        )
    }

    pub(super) fn resolve(&self, result: Result<CreateOrderResponse, KalshiHttpError>) -> bool {
        self.resolve_outcome(result, None)
    }

    pub(super) fn resolve_outcome(
        &self,
        result: Result<CreateOrderResponse, KalshiHttpError>,
        single_body: Option<SingleCreateBody<'_>>,
    ) -> bool {
        if result.as_ref().is_err_and(is_rate_limited) {
            self.reject(RATE_LIMITED_REASON, false);
            return true;
        }

        self.apply_outcome(result, single_body)
    }

    fn apply_outcome(
        &self,
        result: Result<CreateOrderResponse, KalshiHttpError>,
        single_body: Option<SingleCreateBody<'_>>,
    ) -> bool {
        let reason = result.as_ref().err().map(rejection_reason);

        let (outcome, due_post_only) = match &result {
            Ok(ack) => (
                self.acknowledge(ack)
                    .map_err(|e| CommandFailure::ambiguous(e.to_string())),
                false,
            ),
            Err(e) => {
                let due_post_only = post_only_rejection(e);
                (Err(classify_failure(e)), due_post_only)
            }
        };

        let resolved = !matches!(&outcome, Err(CommandFailure::Ambiguous(_)));

        if let Err(failure) = outcome {
            match failure {
                CommandFailure::NotSent(_) | CommandFailure::VenueRejected(_) => {
                    self.reject(reason.as_deref().unwrap_or("Order rejected"), due_post_only);
                }
                CommandFailure::Ambiguous(reason) => {
                    if let Some(SingleCreateBody(body)) = single_body {
                        let bytes = match &result {
                            Ok(_) => body,
                            Err(e) => {
                                retained_success_body(e).map(|retained| body.unwrap_or(retained))
                            }
                        };
                        let evidence = bytes.map(create_response_evidence).transpose();
                        let disqualified = result.is_ok()
                            || match &evidence {
                                Err(_) => true,
                                Ok(evidence) => evidence
                                    .as_ref()
                                    .is_some_and(CreateResponseEvidence::is_affirmative),
                            };

                        let mut state = self
                            .state
                            .lock()
                            .expect("private state lock is not poisoned");
                        self.ready.store(false, Ordering::Release);
                        state.resolve_single_create(&self.order, disqualified);

                        if let Ok(ack) = result {
                            let client = match ack.client_order_id {
                                Field::Value(client) => Some(client),
                                Field::Missing | Field::Null => None,
                            };
                            state.observe_affirmative_order(client.as_deref(), Some(&ack.order_id));
                        }

                        if let Ok(Some(evidence)) = evidence {
                            for client in evidence.clients {
                                state.observe_affirmative_order(Some(&client), None);
                            }

                            for venue in evidence.venues {
                                state.observe_affirmative_order(None, Some(&venue));
                            }
                        }
                        state.invalidate_coverage();
                    } else {
                        self.invalidate();
                    }
                    log::warn!("Kalshi submission requires recovery: {reason}");
                }
            }
        }

        if !self.cancellation.is_cancelled()
            && self.refresh.send(PrivateStreamCommand::Refresh).is_err()
        {
            log::warn!("Kalshi submission recovery stopped");
        }

        resolved
    }

    pub(super) fn invalidate(&self) {
        self.ready.store(false, Ordering::Release);
        self.state
            .lock()
            .expect("private state lock is not poisoned")
            .invalidate_coverage();
    }

    pub(super) fn reject(&self, reason: &str, due_post_only: bool) {
        let result = self
            .state
            .lock()
            .expect("private state lock is not poisoned")
            .reject_submission(
                self.order.client_order_id(),
                reason,
                due_post_only,
                &self.emitter,
                Some(self.command_id),
            );

        if let Err(e) = result {
            log::warn!("Kalshi submission retains venue evidence: {e}");
        }
    }

    pub(super) fn deny(&mut self, reason: &str) {
        let result = self
            .state
            .lock()
            .expect("private state lock is not poisoned")
            .deny_submission(
                &mut self.order,
                reason,
                &self.emitter,
                Some(self.command_id),
            );

        if let Err(e) = result {
            log::warn!("Kalshi submission denial could not be routed: {e}");
        }
    }

    fn acknowledge(&self, ack: &CreateOrderResponse) -> anyhow::Result<()> {
        anyhow::ensure!(
            ack.client_order_id == Field::Value(self.order.client_order_id().to_string()),
            "Kalshi acknowledgement client identity mismatch"
        );
        check_valid_string_ascii(&ack.order_id, "value")?;
        anyhow::ensure!(
            ack.fill_count.0 >= Decimal::ZERO
                && ack.remaining_count.0 >= Decimal::ZERO
                && ack.fill_count.0.normalize().scale() <= 2
                && ack.remaining_count.0.normalize().scale() <= 2
                && ack
                    .fill_count
                    .0
                    .checked_add(ack.remaining_count.0)
                    .is_some_and(|qty| qty <= self.request.count.0),
            "Kalshi acknowledgement counts are invalid"
        );
        let nanos = u64::try_from(ack.ts_ms)?
            .checked_mul(1_000_000)
            .context("Kalshi acknowledgement timestamp overflow")?;
        let ts_event = UnixNanos::from(nanos);
        let venue_id = VenueOrderId::new(&ack.order_id);

        self.state
            .lock()
            .expect("private state lock is not poisoned")
            .acknowledge(
                self.order.client_order_id(),
                venue_id,
                ts_event,
                ack.fill_count.0,
                &self.emitter,
                Some(self.command_id),
            )
    }
}

impl Drop for Submission {
    fn drop(&mut self) {
        if self.order.status() == OrderStatus::Initialized {
            let reason = OrderDeniedReason::ValidationFailed {
                detail: "Kalshi submission canceled before dispatch".into(),
            };

            self.deny(&reason.to_string());
        }
    }
}

// A session also requires the recovered state that admitted the command to remain current
pub(super) fn transport(
    http: &KalshiHttpClient,
    state: &Arc<Mutex<PrivateState>>,
    ws_client: &KalshiWebSocketClient,
    cancellation: &CancellationToken,
    epoch: Option<(u64, u64)>,
    session: Option<String>,
) -> KalshiHttpClient {
    let state = Arc::clone(state);
    let ws_client = ws_client.clone();
    let cancellation = cancellation.clone();
    http.clone()
        .with_dispatch_check(cancellation.clone(), move || {
            let state = state.lock().expect("private state lock is not poisoned");
            !cancellation.is_cancelled()
                && epoch.is_some()
                && ws_client.connection_epoch() == epoch
                && session
                    .as_ref()
                    .is_none_or(|session| state.session == *session && state.epoch == epoch)
                && !state
                    .barrier
                    .lock()
                    .expect("settlement barrier lock")
                    .is_blocked()
        })
}

// Checks only cached instrument terms; Kalshi validates market and exchange state on receipt
pub(super) fn prepare(
    order: &OrderAny,
    definition: &BinaryOption,
    request: &CreateOrderRequest,
) -> anyhow::Result<Decimal> {
    let qty = order.quantity();
    anyhow::ensure!(
        qty.as_decimal() % definition.size_increment.as_decimal() == Decimal::ZERO
            && definition.min_quantity.is_none_or(|min| qty >= min)
            && definition.max_quantity.is_none_or(|max| qty <= max),
        "Kalshi quantity violates instrument limits"
    );
    let ranges: Vec<PriceRange> = serde_json::from_value(
        definition
            .info
            .as_ref()
            .and_then(|info| info.get("market"))
            .and_then(|market| market.get("price_ranges"))
            .context("Kalshi market price grid missing")?
            .clone(),
    )?;
    anyhow::ensure!(
        KalshiPriceGrid::new(&ranges)?.contains(request.price.0),
        "Kalshi price is off the market grid"
    );

    account::hold(
        order.order_side(),
        order.leaves_qty().as_decimal(),
        request.price.0,
    )
}

/// Builds the V2 limit request the execution client sends for one order.
///
/// Prices use at most four decimal places and counts at most two. A GTD expiry must be a future
/// whole Unix second on the realtime clock. The returned request is not sent and does not reserve
/// funds.
///
/// # Errors
///
/// Returns an error if the order type, time in force, quantity mode, instruction combination,
/// expiry, ticker, submission parameter, or exact price or count is unsupported.
pub fn request(
    order: &OrderAny,
    params: Option<&Params>,
    shard: u32,
    subaccount: u32,
) -> Result<CreateOrderRequest, OrderDeniedReason> {
    if !KALSHI_SUPPORTED_ORDER_TYPES.contains(&order.order_type()) {
        return Err(OrderDeniedReason::UnsupportedOrderType {
            order_type: order.order_type(),
        });
    }

    if !matches!(
        order.time_in_force(),
        TimeInForce::Gtc | TimeInForce::Ioc | TimeInForce::Fok | TimeInForce::Gtd
    ) {
        return Err(OrderDeniedReason::UnsupportedTimeInForce(
            order.time_in_force(),
        ));
    }

    if order.is_reduce_only() && order.time_in_force() != TimeInForce::Ioc {
        return Err(OrderDeniedReason::UnsupportedReduceOnly);
    }

    if order.is_quote_quantity() {
        return Err(OrderDeniedReason::unsupported_quote_quantity());
    }

    let validated = (|| -> anyhow::Result<_> {
        anyhow::ensure!(
            order.display_qty().is_none()
                && !order.is_contingency()
                && order.linked_order_ids().is_none()
                && order.parent_order_id().is_none()
                && !order.is_emulated()
                && order.exec_algorithm_id().is_none(),
            "unsupported Kalshi limit instruction combination"
        );
        anyhow::ensure!(
            !order.is_post_only()
                || matches!(order.time_in_force(), TimeInForce::Gtc | TimeInForce::Gtd),
            "Kalshi post-only requires GTC or GTD"
        );
        let expiration_time = expiry(
            order,
            nautilus_core::time::get_atomic_clock_realtime().get_time_ns(),
        )?;
        let price = order
            .price()
            .context("Kalshi limit price missing")?
            .as_decimal()
            .normalize();
        let count = order.quantity().as_decimal().normalize();
        anyhow::ensure!(
            price > Decimal::ZERO
                && price < Decimal::ONE
                && price.scale() <= 4
                && count > Decimal::ZERO
                && count.scale() <= 2,
            "invalid exact Kalshi quantity or price"
        );
        let (stp, cancel_on_pause) = flags(params)?;

        Ok(CreateOrderRequest {
            ticker: crate::common::parse::parse_ticker(order.instrument_id())?,
            side: if order.order_side() == OrderSide::Buy {
                BookSide::Bid
            } else {
                BookSide::Ask
            },
            count: FixedPoint(count),
            price: FixedPoint(price),
            time_in_force: match order.time_in_force() {
                TimeInForce::Ioc => VenueTimeInForce::ImmediateOrCancel,
                TimeInForce::Fok => VenueTimeInForce::FillOrKill,
                _ => VenueTimeInForce::GoodTillCanceled,
            },
            self_trade_prevention_type: stp,
            subaccount,
            exchange_index: shard,
            client_order_id: Some(order.client_order_id().to_string()),
            expiration_time,
            post_only: Some(order.is_post_only()),
            cancel_order_on_pause: Some(cancel_on_pause),
            reduce_only: Some(order.is_reduce_only()),
        })
    })();

    validated.map_err(|e| OrderDeniedReason::ValidationFailed {
        detail: e.to_string(),
    })
}

fn expiry(order: &OrderAny, now: UnixNanos) -> anyhow::Result<Option<i64>> {
    if order.time_in_force() != TimeInForce::Gtd {
        anyhow::ensure!(order.expire_time().is_none(), "Kalshi expiry requires GTD");
        return Ok(None);
    }

    let expires = order.expire_time().context("Kalshi GTD expiry missing")?;
    anyhow::ensure!(
        expires.as_u64().is_multiple_of(1_000_000_000),
        "Kalshi GTD expiry must use whole Unix seconds"
    );
    anyhow::ensure!(expires > now, "Kalshi GTD expiry must be in the future");
    Ok(Some(i64::try_from(expires.as_u64() / 1_000_000_000)?))
}

fn flags(params: Option<&Params>) -> anyhow::Result<(SelfTradePrevention, bool)> {
    let mut stp = SelfTradePrevention::TakerAtCross;
    let mut cancel_on_pause = false;

    if let Some(params) = params {
        for (key, value) in params {
            match key.as_str() {
                "self_trade_prevention_type" => {
                    stp = serde_json::from_value(value.clone())
                        .context("unsupported Kalshi self-trade prevention")?;
                }
                "cancel_order_on_pause" => {
                    cancel_on_pause = value.as_bool().context("invalid Kalshi cancel-on-pause")?;
                }
                _ => anyhow::bail!("unsupported Kalshi submission parameter"),
            }
        }
    }

    Ok((stp, cancel_on_pause))
}

pub(super) fn is_rate_limited(error: &KalshiHttpError) -> bool {
    matches!(
        error,
        KalshiHttpError::Venue { status: 429, .. }
            | KalshiHttpError::Http { status: 429, .. }
            | KalshiHttpError::Status(429)
    )
}

pub(super) fn classify_failure(error: &KalshiHttpError) -> CommandFailure {
    let reason = error.to_string();
    if error.is_definitely_not_sent() {
        CommandFailure::not_sent(reason)
    } else if matches!(
        venue_code(error),
        // Kalshi answers operations on a closed or settled market with HTTP 409
        Some((400 | 401 | 403 | 409, code)) if rejection_code(code).is_some()
    ) {
        CommandFailure::venue_rejected(reason)
    } else {
        CommandFailure::ambiguous(reason)
    }
}

#[derive(Clone, Copy)]
pub(super) struct SingleCreateBody<'a>(pub(super) Option<&'a [u8]>);

fn retained_success_body(error: &KalshiHttpError) -> Option<&[u8]> {
    match error {
        KalshiHttpError::Decode {
            status: 200..=299,
            evidence,
            ..
        }
        | KalshiHttpError::Response {
            status: 200..=299,
            evidence,
            ..
        } => Some(evidence.body.expose_secret().as_bytes()),
        KalshiHttpError::AfterSend(source) => retained_success_body(source),
        _ => None,
    }
}

#[derive(Default)]
struct CreateResponseEvidence {
    clients: Vec<String>,
    venues: Vec<String>,
    affirmative_amount: bool,
}

impl CreateResponseEvidence {
    fn is_affirmative(&self) -> bool {
        self.affirmative_amount || !self.clients.is_empty() || !self.venues.is_empty()
    }
}

struct CreateResponseVisitor<'de> {
    evidence: CreateResponseEvidence,
    pending: Vec<&'de RawValue>,
}

fn create_response_evidence(body: &[u8]) -> anyhow::Result<CreateResponseEvidence> {
    let root = serde_json::from_str::<&RawValue>(std::str::from_utf8(body)?)?;
    let mut visitor = CreateResponseVisitor {
        evidence: CreateResponseEvidence::default(),
        pending: vec![root],
    };

    while let Some(value) = visitor.pending.pop() {
        let raw = value.get();
        let mut body = serde_json::Deserializer::from_str(raw);
        match raw.as_bytes().first() {
            Some(b'{') => body.deserialize_map(&mut visitor)?,
            Some(b'[') => body.deserialize_seq(&mut visitor)?,
            _ => (),
        }
    }

    Ok(visitor.evidence)
}

impl<'de> Visitor<'de> for &mut CreateResponseVisitor<'de> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a create-order response object or array")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Self::Value, A::Error> {
        // Visit each member independently so later values cannot erase earlier evidence
        while let Some((field, value)) = fields.next_entry::<String, &RawValue>()? {
            if value.get().starts_with(['{', '[']) {
                self.pending.push(value);
                continue;
            }

            match field.as_str() {
                "client_order_id" => {
                    if let Ok(client) = serde_json::from_str::<String>(value.get()) {
                        self.evidence.clients.push(client);
                    }
                }
                "order_id" => {
                    if let Ok(venue) = serde_json::from_str::<String>(value.get())
                        && valid_create_venue_id(&venue)
                    {
                        self.evidence.venues.push(venue);
                    }
                }
                "fill_count" | "remaining_count" | "average_fill_price" | "average_fee_paid" => {
                    self.evidence.affirmative_amount |= is_positive_create_amount(value.get());
                }
                _ => (),
            }
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut elements: A) -> Result<Self::Value, A::Error> {
        while let Some(value) = elements.next_element::<&RawValue>()? {
            if value.get().starts_with(['{', '[']) {
                self.pending.push(value);
            }
        }
        Ok(())
    }
}

fn valid_create_venue_id(venue: &str) -> bool {
    check_valid_string_ascii(venue, "venue_order_id").is_ok()
}

fn is_positive_create_amount(value: &str) -> bool {
    if value.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        // A nonnegative JSON number is positive if its significand has a nonzero digit,
        // even when the value cannot be represented by Decimal.
        return value
            .bytes()
            .take_while(|digit| !matches!(digit, b'e' | b'E'))
            .any(|digit| matches!(digit, b'1'..=b'9'));
    }

    let Ok(amount) = serde_json::from_str::<String>(value) else {
        return false;
    };
    let is_digits =
        |part: &str| !part.is_empty() && part.bytes().all(|digit| digit.is_ascii_digit());
    let valid = match amount.split_once('.') {
        Some((whole, fraction)) => is_digits(whole) && is_digits(fraction),
        None => is_digits(&amount),
    };
    valid && amount.bytes().any(|digit| matches!(digit, b'1'..=b'9'))
}

fn venue_code(error: &KalshiHttpError) -> Option<(u16, &str)> {
    let KalshiHttpError::Venue { status, evidence } = error else {
        return None;
    };

    let Field::Value(code) = &evidence.venue.as_ref()?.code else {
        return None;
    };

    Some((*status, code))
}

// Recovery uses this reason to distinguish proven unsent submissions from venue rejections
pub(super) const NOT_SENT_REASON: &str = "Order was not sent";
pub(super) const RATE_LIMITED_REASON: &str = "rate limited (HTTP 429)";
pub(super) const POST_ONLY_CROSS_REASON: &str = "Post-only order would cross";

fn post_only_rejection(error: &KalshiHttpError) -> bool {
    let KalshiHttpError::Venue {
        status: 400,
        evidence,
    } = error
    else {
        return false;
    };

    let Some(venue) = evidence.venue.as_ref() else {
        return false;
    };

    post_only_error(venue)
}

pub(super) fn post_only_error(error: &VenueError) -> bool {
    matches!(&error.code, Field::Value(code) if code == "post_only_cross")
        || matches!(&error.code, Field::Value(code) if code == "invalid_order")
            && matches!(&error.details, Field::Value(details) if details == "post only cross")
}

pub(super) fn rejection_reason(error: &KalshiHttpError) -> String {
    if post_only_rejection(error) {
        return POST_ONLY_CROSS_REASON.into();
    }

    let Some((_, code)) = venue_code(error) else {
        return NOT_SENT_REASON.into();
    };

    rejection_code(code).unwrap_or("Order rejected").into()
}

pub(super) fn rejection_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "invalid_order" => "Invalid order",
        "insufficient_balance" => "Insufficient balance",
        "market_closed" => "Market closed",
        "market_inactive" => "Market inactive",
        "invalid_parameters" => "Invalid parameters",
        "invalid_order_size" => "Invalid order size",
        "invalid_order_price" => "Invalid order price",
        "post_only_cross" => POST_ONLY_CROSS_REASON,
        "authentication_error" => "Authentication failed",
        _ => return None,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::HashMap;

    use nautilus_common::messages::ExecutionEvent;
    use nautilus_live::task::TaskGroup;
    use nautilus_model::{
        enums::AccountType,
        events::OrderEventAny,
        orders::builder::OrderTestBuilder,
        types::{Currency, Price, Quantity},
    };
    use rstest::rstest;

    use super::*;
    use crate::http::error::ResponseEvidence;

    #[allow(dead_code, reason = "shared key fixtures serve several suites")]
    mod keys {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/integration/keys.rs"
        ));
    }

    pub(in crate::execution) fn pending() -> (
        Submission,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        tokio::sync::mpsc::UnboundedReceiver<PrivateStreamCommand>,
    ) {
        pending_with_id("drop-before-send")
    }

    pub(in crate::execution) fn pending_with_id(
        client_order_id: &str,
    ) -> (
        Submission,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        tokio::sync::mpsc::UnboundedReceiver<PrivateStreamCommand>,
    ) {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let market =
            serde_json::from_value(fixtures["definitions"]["live"]["market"].clone()).unwrap();
        let event =
            serde_json::from_value(fixtures["definitions"]["live"]["event"].clone()).unwrap();
        let definition =
            crate::http::parse::parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(definition.id)
            .client_order_id(client_order_id.into())
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let request = request(&order, None, 3, 0).unwrap();

        let transport = crate::config::KalshiDataClientConfig {
            api_key_id: Some("drop-test".into()),
            private_key: Some(keys::rsa_pkcs8().into()),
            ..Default::default()
        };

        let http = KalshiHttpClient::new_authenticated(&transport).unwrap();
        let (ws_client, _) = KalshiWebSocketClient::new(transport).unwrap();
        let (sender, output) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            nautilus_core::time::get_atomic_clock_realtime(),
            order.trader_id(),
            "KALSHI-007".into(),
            AccountType::Cash,
            Some(Currency::USD()),
        );

        emitter.set_sender(sender);
        let state = Arc::new(Mutex::new(PrivateState::new()));
        let session = state.lock().unwrap().session.clone();
        let (refresh, refresh_rx) = tokio::sync::mpsc::unbounded_channel();

        (
            Submission {
                command_id: UUID4::new(),
                order,
                position_qty: None,
                definition,
                request,
                http,
                state,
                emitter,
                ready: Arc::new(AtomicBool::new(false)),
                ws_client,
                epoch: (0, 0),
                refresh,
                session,
                cancellation: CancellationToken::new(),
            },
            output,
            refresh_rx,
        )
    }

    #[rstest]
    fn ambiguous_submission_invalidates_readiness_until_account_recovery() {
        let (submission, mut output, _) = pending();
        submission.ready.store(true, Ordering::Release);

        submission.state.lock().unwrap().epoch = Some((3, 4));

        let resolved = submission.resolve(Err(KalshiHttpError::Status(503)));

        assert!(!resolved);
        assert!(!submission.ready.load(Ordering::Acquire));
        assert_eq!(submission.state.lock().unwrap().epoch, None);
        assert!(output.try_recv().is_err());
    }

    #[rstest]
    fn status_only_429_rejects_submission_and_releases_reservation() {
        let (mut submission, mut output, mut refresh_rx) = pending();
        let id = submission.order.client_order_id();
        {
            let mut state = submission.state.lock().unwrap();
            state.ledger.refresh(Decimal::ONE, HashMap::new()).unwrap();
            state
                .submit(
                    &mut submission.order,
                    Decimal::new(75, 2),
                    None,
                    &submission.emitter,
                    Some(submission.command_id),
                )
                .unwrap();
            state.epoch = Some(submission.epoch);
        }
        submission.ready.store(true, Ordering::Release);

        assert!(submission.resolve(Err(KalshiHttpError::Status(429))));
        // A definitive 429 rejection skips the immediate recovery refresh.
        assert!(refresh_rx.try_recv().is_err());
        assert!(submission.ready.load(Ordering::Acquire));
        let state = submission.state.lock().unwrap();
        assert_eq!(state.epoch, Some(submission.epoch));
        assert_eq!(state.orders[&id].order.status(), OrderStatus::Rejected);
        assert_eq!(
            state.ledger.balance().unwrap().locked.as_decimal(),
            Decimal::ZERO
        );
        let rejected: Vec<_> = std::iter::from_fn(|| output.try_recv().ok())
            .filter_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Rejected(event)) => Some(event),
                _ => None,
            })
            .collect();
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].client_order_id, id);
        assert_eq!(rejected[0].reason.as_str(), "rate limited (HTTP 429)");
        assert!(!rejected[0].due_post_only);
    }

    #[rstest]
    #[case::unfilled(0, 125, false)]
    #[case::partially_filled(25, 100, true)]
    #[case::short_remaining(0, 100, false)]
    fn acknowledgement_invalidates_readiness_only_for_uncovered_fills(
        #[case] filled: i64,
        #[case] remaining: i64,
        #[case] invalidated: bool,
    ) {
        let (mut submission, mut output, _) = pending();
        let id = submission.order.client_order_id();

        {
            let mut state = submission.state.lock().unwrap();
            state.ledger.refresh(Decimal::ONE, HashMap::new()).unwrap();
            state
                .submit(
                    &mut submission.order,
                    Decimal::new(7845, 4),
                    None,
                    &submission.emitter,
                    Some(submission.command_id),
                )
                .unwrap();
            state.epoch = Some((3, 4));
        }

        let ack = CreateOrderResponse {
            order_id: "ack-venue".into(),
            fill_count: FixedPoint(Decimal::new(filled, 2)),
            remaining_count: FixedPoint(Decimal::new(remaining, 2)),
            ts_ms: 1_792_800_001_000,
            client_order_id: Field::Value(id.to_string()),
            average_fill_price: Field::Missing,
            average_fee_paid: Field::Missing,
        };

        submission.acknowledge(&ack).unwrap();

        let state = submission.state.lock().unwrap();
        assert_eq!(state.epoch.is_none(), invalidated);
        assert_eq!(
            state.orders[&id].order.venue_order_id(),
            Some("ack-venue".into())
        );
        assert!(matches!(output.try_recv(), Ok(ExecutionEvent::Account(_))));
        assert!(matches!(
            output.try_recv(),
            Ok(ExecutionEvent::Order(OrderEventAny::Submitted(_)))
        ));
        assert!(matches!(
            output.try_recv(),
            Ok(ExecutionEvent::Order(OrderEventAny::Accepted(_)))
        ));
        assert!(output.is_empty());
    }

    #[rstest]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn pending_command_drop_delivers_one_denial(#[values(false, true)] forced: bool) {
        let (submission, mut output, _) = pending();
        let id = submission.order.client_order_id();
        let state = Arc::clone(&submission.state);
        let tasks = TaskGroup::new();

        if forced {
            let (started, ready) = tokio::sync::oneshot::channel();
            tasks
                .spawn(async move {
                    started.send(()).unwrap();
                    std::future::pending::<()>().await;
                    submission.run().await;
                })
                .unwrap();

            ready.await.unwrap();
            tasks.abort();
            tasks
                .finish_shutdown(
                    std::time::Duration::from_secs(1),
                    std::time::Duration::from_secs(1),
                )
                .await
                .unwrap();
        } else {
            tasks.begin_shutdown();
            assert!(tasks.spawn(submission.run()).is_err());
        }

        let event = output.try_recv().unwrap();

        let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
            panic!("expected Denied");
        };

        assert_eq!(denied.client_order_id, id);
        assert_eq!(
            denied.reason.as_str(),
            "VALIDATION_FAILED: Kalshi submission canceled before dispatch"
        );
        assert!(output.try_recv().is_err());
        assert_eq!(
            state.lock().unwrap().orders[&id].order.status(),
            OrderStatus::Denied
        );
    }

    #[rstest]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn canceled_submission_is_denied_without_a_hold() {
        let (submission, mut output, _) = pending();
        let id = submission.order.client_order_id();
        let state = Arc::clone(&submission.state);
        state
            .lock()
            .unwrap()
            .ledger
            .refresh(Decimal::ONE, HashMap::new())
            .unwrap();
        submission.cancellation.cancel();

        submission.run().await;

        let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = output.try_recv().unwrap()
        else {
            panic!("expected Denied");
        };

        let state = state.lock().unwrap();
        assert_eq!(denied.client_order_id, id);
        assert_eq!(
            denied.reason.as_str(),
            "VALIDATION_FAILED: Kalshi submission canceled before dispatch"
        );
        assert!(output.try_recv().is_err());
        assert_eq!(state.orders[&id].order.status(), OrderStatus::Denied);
        assert_eq!(
            state.ledger.balance().unwrap().locked.as_decimal(),
            Decimal::ZERO
        );
    }

    #[rstest]
    #[case(400, "insufficient_balance", true)]
    #[case(400, "post_only_cross", true)]
    #[case(403, "authentication_error", true)]
    #[case(409, "market_inactive", true)]
    #[case(400, "duplicate_client_order_id", false)]
    #[case(409, "duplicate_client_order_id", false)]
    #[case(400, "unrecognized_outcome", false)]
    #[case(429, "too_many_requests", false)]
    #[case(503, "invalid_order", false)]
    fn failure_classification_requires_definitive_rejection(
        #[case] status: u16,
        #[case] code: &str,
        #[case] rejected: bool,
    ) {
        let error = KalshiHttpError::Venue {
            status,
            evidence: Box::new(ResponseEvidence {
                body: "redacted".into(),
                venue: Some(VenueError {
                    code: Field::Value(code.into()),
                    message: Field::Missing,
                    details: Field::Missing,
                }),
                retry_after: None,
                request_id: None,
            }),
        };

        let reason = error.to_string();
        let expected = if rejected {
            CommandFailure::venue_rejected(reason)
        } else {
            CommandFailure::ambiguous(reason)
        };

        assert_eq!(classify_failure(&error), expected);
    }

    #[rstest]
    #[case(400, "post_only_cross", None, true)]
    #[case(400, "invalid_order", Some("post only cross"), true)]
    #[case(400, "invalid_order", Some("invalid quantity"), false)]
    #[case(400, "invalid_order", None, false)]
    #[case(400, "insufficient_balance", Some("post only cross"), false)]
    #[case(503, "invalid_order", Some("post only cross"), false)]
    #[case(503, "post_only_cross", None, false)]
    fn post_only_rejection_requires_specific_venue_evidence(
        #[case] status: u16,
        #[case] code: &str,
        #[case] details: Option<&str>,
        #[case] expected: bool,
    ) {
        let error = KalshiHttpError::Venue {
            status,
            evidence: Box::new(ResponseEvidence {
                body: "redacted".into(),
                venue: Some(VenueError {
                    code: Field::Value(code.into()),
                    message: Field::Missing,
                    details: details.map_or(Field::Missing, |value| Field::Value(value.into())),
                }),
                retry_after: None,
                request_id: None,
            }),
        };

        assert_eq!(post_only_rejection(&error), expected);

        if expected {
            assert_eq!(rejection_reason(&error), "Post-only order would cross");
        }
    }

    #[rstest]
    #[case(KalshiHttpError::Quota("local quota"), true)]
    #[case(KalshiHttpError::Validation("local validation"), true)]
    #[case(KalshiHttpError::Canceled { dispatched: false }, true)]
    #[case(KalshiHttpError::Canceled { dispatched: true }, false)]
    #[case(KalshiHttpError::Status(503), false)]
    fn local_failure_classification_preserves_dispatch_evidence(
        #[case] error: KalshiHttpError,
        #[case] not_sent: bool,
    ) {
        let reason = error.to_string();
        let expected = if not_sent {
            CommandFailure::not_sent(reason)
        } else {
            CommandFailure::ambiguous(reason)
        };

        assert_eq!(classify_failure(&error), expected);
    }

    #[rstest]
    #[case(TimeInForce::Gtc, "good_till_canceled", None)]
    #[case(TimeInForce::Ioc, "immediate_or_cancel", None)]
    #[case(TimeInForce::Fok, "fill_or_kill", None)]
    #[case(TimeInForce::Gtd, "good_till_canceled", Some(4_102_444_800_i64))]
    fn limit_matrix_encodes_exact_instructions(
        #[case] tif: TimeInForce,
        #[case] wire_tif: &str,
        #[case] expires: Option<i64>,
        #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    ) {
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .instrument_id("EVENT-MARKET.KALSHI".into())
            .client_order_id("matrix-order".into())
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.4321"))
            .side(side)
            .time_in_force(tif)
            .post_only(tif == TimeInForce::Gtd)
            .reduce_only(tif == TimeInForce::Ioc);

        if let Some(expires) = expires {
            builder.expire_time(UnixNanos::from(expires as u64 * 1_000_000_000));
        }

        let order = builder.build();
        let wire = serde_json::to_value(request(&order, None, 3, 0).unwrap()).unwrap();

        let mut expected = serde_json::from_str::<serde_json::Value>(include_str!(
            "../../test_data/rest_requests.json"
        ))
        .unwrap()["limit_matrix"]
            .clone();
        expected["side"] = serde_json::json!(if side == OrderSide::Buy { "bid" } else { "ask" });
        expected["time_in_force"] = serde_json::json!(wire_tif);
        expected["post_only"] = serde_json::json!(tif == TimeInForce::Gtd);
        expected["reduce_only"] = serde_json::json!(tif == TimeInForce::Ioc);
        if let Some(expires) = expires {
            expected["expiration_time"] = expires.into();
        }

        assert_eq!(wire, expected);
    }

    #[rstest]
    #[case(1_000_000_000, 999_999_999, Ok(Some(1)))]
    #[case(
        1_000_000_000,
        1_000_000_000,
        Err("Kalshi GTD expiry must be in the future")
    )]
    #[case(
        1_000_000_000,
        1_000_000_001,
        Err("Kalshi GTD expiry must be in the future")
    )]
    #[case(1_000_000_001, 0, Err("Kalshi GTD expiry must use whole Unix seconds"))]
    fn gtd_expiry_is_exact_and_future(
        #[case] expires: u64,
        #[case] now: u64,
        #[case] expected: Result<Option<i64>, &str>,
    ) {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id("EVENT-MARKET.KALSHI".into())
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.4321"))
            .time_in_force(TimeInForce::Gtd)
            .expire_time(UnixNanos::from(expires))
            .build();
        assert_eq!(
            expiry(&order, UnixNanos::from(now)).map_err(|e| e.to_string()),
            expected.map_err(str::to_owned)
        );
    }
}
