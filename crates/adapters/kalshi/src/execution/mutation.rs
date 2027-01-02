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

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use nautilus_common::messages::execution::{CancelOrder, ModifyOrder};
use nautilus_core::{
    UUID4, UnixNanos, datetime::NANOSECONDS_IN_MILLISECOND, time::get_atomic_clock_realtime,
};
use nautilus_live::{ExecutionEventEmitter, execution::failure::CommandFailure};
use nautilus_model::{
    enums::OrderType,
    events::{
        OrderCancelDenied, OrderCancelRejected, OrderDeniedReason, OrderEventAny,
        OrderModifyDenied, OrderModifyRejected, OrderUpdated,
    },
    identifiers::ClientOrderId,
    instruments::BinaryOption,
    orders::{Order, OrderAny},
    types::{Price, Quantity},
};
use nautilus_network::dst::time::Instant;
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;

use super::{context::PrivateState, reports, stream::PrivateStreamCommand, submit};
use crate::{
    http::{
        client::KalshiHttpClient,
        error::KalshiHttpError,
        models::{Field, FixedPoint},
        query::{AccountQuery, AmendOrderRequest, CreateOrderRequest, DecreaseOrderRequest},
    },
    websocket::client::KalshiWebSocketClient,
};

pub(super) const ADMISSION_TIMEOUT: Duration = Duration::from_secs(15);
const ADMISSION_TIMEOUT_REASON: &str = "Kalshi change admission timed out before dispatch";

pub(super) struct Mutation {
    pub(super) command: Command,
    pub(super) order: OrderAny,
    pub(super) definition: BinaryOption,
    pub(super) shard: u32,
    pub(super) subaccount: u32,
    pub(super) http: KalshiHttpClient,
    pub(super) state: Arc<Mutex<PrivateState>>,
    pub(super) emitter: ExecutionEventEmitter,
    pub(super) ready: Arc<AtomicBool>,
    pub(super) ws_client: KalshiWebSocketClient,
    pub(super) epoch: (u64, u64),
    pub(super) deadline: Instant,
    pub(super) refresh: tokio::sync::mpsc::UnboundedSender<PrivateStreamCommand>,
    pub(super) cancellation: CancellationToken,
    pub(super) resolved: AtomicBool,
}

impl Mutation {
    pub(super) async fn run(mut self) {
        let prepared = if self.cancellation.is_cancelled() {
            Err(anyhow::anyhow!("Kalshi change canceled before dispatch"))
        } else {
            self.admit()
        };

        let prepared = match prepared {
            Ok(value) => value,
            Err(e) => {
                self.reject_validation(&e.to_string());
                return;
            }
        };

        self.http = submit::transport(
            &self.http,
            &self.state,
            &self.ws_client,
            &self.cancellation,
            self.epoch,
            None,
        );
        let result = self.send(&prepared).await;

        match result {
            Ok((order_id, client_id, ts_ms, remaining)) => {
                let result = self.acknowledge(&order_id, &client_id, ts_ms, remaining);

                if let Err(e) = result {
                    log::warn!("Kalshi change requires recovery: {e}");
                }
            }
            Err(e) if e.is_rate_limited() => {
                self.reject(submit::RATE_LIMITED_REASON);
                return;
            }
            Err(e) => match submit::classify_failure(&e) {
                CommandFailure::NotSent(_) => {
                    self.reject_validation(&submit::rejection_reason(&e));
                }
                CommandFailure::VenueRejected(_) => {
                    self.reject(&submit::rejection_reason(&e));
                }
                CommandFailure::Ambiguous(_) => log::warn!("Kalshi change requires recovery: {e}"),
            },
        }

        if !self.cancellation.is_cancelled()
            && self.refresh.send(PrivateStreamCommand::Refresh).is_err()
        {
            log::warn!("Kalshi change recovery stopped");
        }
    }

    fn admit(&self) -> anyhow::Result<Prepared> {
        let prepared = self.prepare()?;
        let mut state = self
            .state
            .lock()
            .expect("private state lock is not poisoned");

        anyhow::ensure!(Instant::now() < self.deadline, ADMISSION_TIMEOUT_REASON);
        self.check_admission(&state)?;
        let current = &state
            .orders
            .get(&self.order.client_order_id())
            .context("Kalshi change context missing")?
            .order;
        anyhow::ensure!(
            current.instrument_id() == self.order.instrument_id()
                && (current.strategy_id() == self.order.strategy_id()
                    || current.strategy_id().is_external())
                && current.order_side() == self.order.order_side()
                && current.venue_order_id() == self.order.venue_order_id()
                && (matches!(&self.command, Command::Cancel(..))
                    || current.quantity() == self.order.quantity()
                        && current.price() == self.order.price()
                        && current.filled_qty() == self.order.filled_qty()),
            "Kalshi order changed before admission"
        );

        self.mark_dispatched(&mut state, prepared.terms())?;
        Ok(prepared)
    }

    pub(super) fn mark_dispatched(
        &self,
        state: &mut PrivateState,
        terms: Option<(Quantity, Price)>,
    ) -> anyhow::Result<()> {
        let started = state
            .orders
            .get(&self.order.client_order_id())
            .context("Kalshi change context missing")?
            .order
            .ts_last();
        let pending = state
            .mutations
            .get_mut(&self.order.client_order_id())
            .context("Kalshi change claim is missing")?;
        anyhow::ensure!(
            pending.command_id == self.command.id(),
            "Kalshi change claim was replaced"
        );
        pending.started = started;
        pending.terms = terms;
        pending.dispatched = true;
        state.mutations_dispatched.insert(self.command.id());
        self.ready.store(false, Ordering::Release);
        Ok(())
    }

    pub(super) fn acknowledge(
        &self,
        order_id: &str,
        client_id: &Field<String>,
        ts_ms: i64,
        remaining: Option<FixedPoint>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            Some(order_id) == self.order.venue_order_id().as_ref().map(|id| id.as_str()),
            "Kalshi change acknowledgement venue identity mismatch"
        );
        anyhow::ensure!(
            matches!(client_id, Field::Missing)
                || client_id == &Field::Value(self.order.client_order_id().to_string()),
            "Kalshi change acknowledgement client identity mismatch"
        );
        let nanos = u64::try_from(ts_ms)?
            .checked_mul(NANOSECONDS_IN_MILLISECOND)
            .context("Kalshi change timestamp overflow")?;
        let remaining = remaining
            .map(|qty| reports::quantity(qty, self.definition.size_precision))
            .transpose()?;
        let mut state = self
            .state
            .lock()
            .expect("private state lock is not poisoned");

        if let Some(pending) = state
            .mutations
            .get_mut(&self.order.client_order_id())
            .filter(|pending| pending.command_id == self.command.id())
        {
            anyhow::ensure!(
                UnixNanos::from(nanos)
                    >= UnixNanos::from(
                        pending.started.as_u64() / NANOSECONDS_IN_MILLISECOND
                            * NANOSECONDS_IN_MILLISECOND
                    ),
                "stale Kalshi change acknowledgement"
            );
            pending.acknowledgement = Some(Acknowledgement {
                timestamp: UnixNanos::from(nanos),
                remaining,
            });
        }

        Ok(())
    }

    fn check_admission(&self, state: &PrivateState) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.ws_client.connection_epoch() == Some(self.epoch),
            "Kalshi change connection generation changed before admission"
        );
        let current = state
            .orders
            .get(&self.order.client_order_id())
            .context("Kalshi change context missing")?;
        anyhow::ensure!(!current.order.is_closed(), "Kalshi order is already closed");
        anyhow::ensure!(
            !state
                .barrier
                .lock()
                .expect("settlement barrier lock")
                .is_blocked(),
            "Kalshi change is blocked by settlement authority"
        );
        Ok(())
    }

    fn prepare(&self) -> anyhow::Result<Prepared> {
        let prepared = prepare(
            &self.command,
            &self.order,
            self.shard,
            self.subaccount,
            &self.definition,
        )?;

        if let Prepared::Amend { target, request } = &prepared {
            submit::prepare(target, &self.definition, request)?;
        }

        Ok(prepared)
    }

    async fn send(
        &self,
        prepared: &Prepared,
    ) -> Result<(String, Field<String>, i64, Option<FixedPoint>), KalshiHttpError> {
        let venue_id = self
            .order
            .venue_order_id()
            .expect("preparation requires a venue identity");

        match prepared {
            Prepared::Amend { request, .. } => {
                let amendment = AmendOrderRequest {
                    ticker: request.ticker.clone(),
                    side: request.side,
                    price: request.price,
                    count: request.count,
                    exchange_index: request.exchange_index,
                    client_order_id: request.client_order_id.clone(),
                    updated_client_order_id: None,
                    expiration_time: None,
                };

                let ack = self
                    .http
                    .amend_order_for_execution(venue_id.as_str(), self.subaccount, &amendment)
                    .await?;

                let remaining = match ack.remaining_count {
                    Field::Value(value) => Some(value),
                    Field::Missing | Field::Null => None,
                };

                Ok((ack.order_id, ack.client_order_id, ack.ts_ms, remaining))
            }
            Prepared::Decrease { request, .. } => {
                let ack = self
                    .http
                    .decrease_order_for_execution(venue_id.as_str(), self.subaccount, request)
                    .await?;

                if ack.remaining_count.0 < Decimal::ZERO
                    || ack.remaining_count.0.normalize().scale() > 2
                {
                    return Err(KalshiHttpError::Parse(
                        "invalid decrease acknowledgement count".into(),
                    ));
                }

                Ok((
                    ack.order_id,
                    ack.client_order_id,
                    ack.ts_ms,
                    Some(ack.remaining_count),
                ))
            }
            Prepared::Cancel => {
                let query = AccountQuery {
                    subaccount: self.subaccount,
                    exchange_index: self.shard,
                };

                let ticker = self.order.instrument_id().symbol.to_string();
                let ack = self
                    .http
                    .cancel_order_for_market(venue_id.as_str(), &query, Some(&ticker))
                    .await?;

                if ack.reduced_by.0 < Decimal::ZERO || ack.reduced_by.0.normalize().scale() > 2 {
                    return Err(KalshiHttpError::Parse(
                        "invalid cancel acknowledgement count".into(),
                    ));
                }

                Ok((ack.order_id, ack.client_order_id, ack.ts_ms, None))
            }
        }
    }

    pub(super) fn reject_validation(&self, reason: &str) {
        self.resolve_failure(&format!("VALIDATION_FAILED: {reason}"), true);
    }

    pub(super) fn reject(&self, reason: &str) {
        self.resolve_failure(reason, false);
    }

    fn resolve_failure(&self, reason: &str, denied: bool) {
        self.resolved.store(true, Ordering::Relaxed);

        if let Err(e) = self
            .state
            .lock()
            .expect("private state lock is not poisoned")
            .resolve_mutation(&self.command, &self.order, reason, denied, &self.emitter)
        {
            log::warn!("Kalshi change rejection could not be routed: {e}");
        }

        let _ = self.refresh.send(PrivateStreamCommand::Refresh);
    }
}

impl Drop for Mutation {
    fn drop(&mut self) {
        // A repeat of a denied command can hold a new claim under the same ID
        if *self.resolved.get_mut() {
            return;
        }

        let unsent = self
            .state
            .lock()
            .expect("private state lock is not poisoned")
            .mutations
            .get(&self.order.client_order_id())
            .is_some_and(|pending| pending.command_id == self.command.id() && !pending.dispatched);

        if unsent {
            self.reject_validation("Kalshi change canceled before dispatch");
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum Command {
    Modify(ModifyOrder),
    Cancel(CancelOrder, Option<UUID4>),
}

impl Command {
    pub(super) fn id(&self) -> UUID4 {
        match self {
            Self::Modify(cmd) => cmd.command_id,
            Self::Cancel(cmd, _) => cmd.command_id,
        }
    }

    pub(super) fn causation_id(&self) -> UUID4 {
        match self {
            Self::Modify(cmd) => cmd.command_id,
            Self::Cancel(cmd, outcome_causation_id) => {
                outcome_causation_id.unwrap_or(cmd.command_id)
            }
        }
    }

    pub(super) fn client_order_id(&self) -> ClientOrderId {
        match self {
            Self::Modify(cmd) => cmd.client_order_id,
            Self::Cancel(cmd, _) => cmd.client_order_id,
        }
    }

    pub(super) fn outcome(
        &self,
        order: &OrderAny,
        reason: &str,
        denied: bool,
        emitter: &ExecutionEventEmitter,
    ) -> OrderEventAny {
        let ts_event = order
            .events()
            .into_iter()
            .rev()
            .find(|event| {
                !matches!(
                    event,
                    OrderEventAny::PendingUpdate(_)
                        | OrderEventAny::PendingCancel(_)
                        | OrderEventAny::ModifyRejected(_)
                        | OrderEventAny::CancelRejected(_)
                )
            })
            .expect("order has an initialization event")
            .ts_event();

        self.outcome_at(order, ts_event, reason, denied, emitter)
    }

    pub(super) fn outcome_at(
        &self,
        order: &OrderAny,
        ts_event: UnixNanos,
        reason: &str,
        denied: bool,
        emitter: &ExecutionEventEmitter,
    ) -> OrderEventAny {
        let now = get_atomic_clock_realtime().get_time_ns();

        match (self, denied) {
            (Self::Modify(_), true) => OrderEventAny::ModifyDenied(OrderModifyDenied::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                reason.into(),
                UUID4::new(),
                ts_event,
                now,
                order.venue_order_id(),
                Some(emitter.account_id()),
                Some(self.causation_id()),
            )),
            (Self::Modify(_), false) => OrderEventAny::ModifyRejected(OrderModifyRejected::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                reason.into(),
                UUID4::new(),
                ts_event,
                now,
                false,
                order.venue_order_id(),
                Some(emitter.account_id()),
                Some(self.causation_id()),
            )),
            (Self::Cancel(..), true) => OrderEventAny::CancelDenied(OrderCancelDenied::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                reason.into(),
                UUID4::new(),
                ts_event,
                now,
                order.venue_order_id(),
                Some(emitter.account_id()),
                Some(self.causation_id()),
            )),
            (Self::Cancel(..), false) => OrderEventAny::CancelRejected(OrderCancelRejected::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                reason.into(),
                UUID4::new(),
                ts_event,
                now,
                false,
                order.venue_order_id(),
                Some(emitter.account_id()),
                Some(self.causation_id()),
            )),
        }
    }
}

#[derive(Debug)]
pub(super) struct PendingMutation {
    pub(super) command_id: UUID4,
    pub(super) causation_id: UUID4,
    pub(super) started: UnixNanos,
    pub(super) dispatched: bool,
    pub(super) acknowledgement: Option<Acknowledgement>,
    pub(super) terms: Option<(Quantity, Price)>,
}

impl PendingMutation {
    pub(super) fn matches_update(&self, quantity: Quantity, price: Price) -> bool {
        self.dispatched
            && self.terms.is_some_and(|(target_qty, target_price)| {
                price == target_price
                    && (quantity == target_qty
                        || self
                            .acknowledgement
                            .as_ref()
                            .is_some_and(|ack| ack.remaining.is_some())
                            && quantity >= target_qty)
            })
    }

    pub(super) fn matches_cancel(&self) -> bool {
        self.dispatched && self.terms.is_none()
    }

    pub(super) fn covered(&self, order: &OrderAny, source_ts: UnixNanos) -> bool {
        if order.is_closed() {
            return true;
        }

        let Some(ack) = &self.acknowledgement else {
            return false;
        };

        source_ts >= self.started.max(ack.timestamp)
            && ack
                .remaining
                .is_none_or(|remaining| order.leaves_qty() <= remaining)
            && self.terms.is_some_and(|(qty, price)| {
                order.price() == Some(price)
                    && (order.quantity() == qty
                        || ack.remaining.is_some() && order.quantity() >= qty)
            })
    }
}

#[derive(Debug)]
pub(super) struct Acknowledgement {
    timestamp: UnixNanos,
    remaining: Option<Quantity>,
}

enum Prepared {
    Amend {
        target: Box<OrderAny>,
        request: CreateOrderRequest,
    },
    Decrease {
        request: DecreaseOrderRequest,
        quantity: Quantity,
        price: Price,
    },
    Cancel,
}

impl Prepared {
    fn terms(&self) -> Option<(Quantity, Price)> {
        match self {
            Self::Amend { target, .. } => {
                Some((target.quantity(), target.price().expect("limit price")))
            }
            Self::Decrease {
                quantity, price, ..
            } => Some((*quantity, *price)),
            Self::Cancel => None,
        }
    }
}

fn prepare(
    command: &Command,
    order: &OrderAny,
    shard: u32,
    subaccount: u32,
    definition: &BinaryOption,
) -> anyhow::Result<Prepared> {
    anyhow::ensure!(
        order.order_type() == OrderType::Limit
            && order.venue_order_id().is_some()
            && !order.is_closed(),
        "Kalshi change requires an open venue limit order"
    );

    let cmd = match command {
        Command::Modify(cmd) => cmd,
        Command::Cancel(..) => return Ok(Prepared::Cancel),
    };

    anyhow::ensure!(
        cmd.params.as_ref().is_none_or(|params| params.is_empty()) && cmd.trigger_price.is_none(),
        "unsupported Kalshi modification parameters"
    );
    let quantity = cmd.quantity.unwrap_or(order.quantity());
    let price = cmd
        .price
        .or(order.price())
        .context("Kalshi limit price missing")?;
    let qty = quantity.as_decimal();
    anyhow::ensure!(
        qty >= order.filled_qty().as_decimal()
            && qty.normalize().scale() <= 2
            && qty % definition.size_increment.as_decimal() == Decimal::ZERO
            && definition.max_quantity.is_none_or(|max| quantity <= max),
        "invalid Kalshi amendment quantity"
    );
    anyhow::ensure!(
        quantity != order.quantity() || Some(price) != order.price(),
        "Kalshi amendment does not change order terms"
    );

    if Some(price) == order.price() && quantity < order.quantity() {
        return Ok(Prepared::Decrease {
            request: DecreaseOrderRequest {
                exchange_index: shard,
                reduce_by: Some(FixedPoint(order.quantity().as_decimal() - qty)),
                reduce_to: None,
                market_ticker: Some(order.instrument_id().symbol.to_string()),
            },
            quantity,
            price,
        });
    }

    let mut target = order.clone();
    let now = get_atomic_clock_realtime().get_time_ns();

    let event = OrderUpdated::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        quantity,
        UUID4::new(),
        now,
        now,
        false,
        order.venue_order_id(),
        order.account_id(),
        Some(price),
        None,
        None,
        false,
        Some(cmd.command_id),
    );

    target.apply(OrderEventAny::Updated(event))?;

    let create =
        submit::request(&target, None, shard, subaccount).map_err(|reason| match reason {
            OrderDeniedReason::ValidationFailed { detail } => anyhow::anyhow!(detail),
            reason => anyhow::anyhow!(reason.to_string()),
        })?;

    Ok(Prepared::Amend {
        target: Box::new(target),
        request: create,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use nautilus_common::messages::ExecutionEvent;
    use nautilus_core::Params;
    use nautilus_model::{
        enums::{LiquiditySide, OrderSide, OrderStatus, TimeInForce},
        events::{OrderAccepted, OrderFilled, OrderSubmitted},
        identifiers::VenueOrderId,
        orders::builder::OrderTestBuilder,
        types::{Currency, Money},
    };
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("filled", "invalid Kalshi amendment quantity")]
    #[case("precision", "invalid Kalshi amendment quantity")]
    #[case("maximum", "invalid Kalshi amendment quantity")]
    #[case("trigger", "unsupported Kalshi modification parameters")]
    #[case("expiry", "unsupported Kalshi modification parameters")]
    #[case("unchanged", "Kalshi amendment does not change order terms")]
    #[case("remaining", "")]
    #[case("price", "invalid exact Kalshi quantity or price")]
    fn local_modification_boundaries(#[case] mode: &str, #[case] reason: &str) {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let market =
            serde_json::from_value(fixture["definitions"]["live"]["market"].clone()).unwrap();
        let event =
            serde_json::from_value(fixture["definitions"]["live"]["event"].clone()).unwrap();
        let mut definition =
            crate::http::parse::parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        definition.max_quantity = Some(Quantity::from("2.00"));
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(definition.id)
            .quantity(Quantity::from("2.00"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                VenueOrderId::from("venue-order"),
                "KALSHI-007".into(),
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                None,
            )))
            .unwrap();
        order
            .apply(OrderEventAny::Filled(OrderFilled::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                VenueOrderId::from("venue-order"),
                "KALSHI-007".into(),
                "fill-a".into(),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from("0.25"),
                Price::from("0.600000"),
                Currency::USD(),
                LiquiditySide::Taker,
                UUID4::new(),
                UnixNanos::from(3),
                UnixNanos::from(3),
                false,
                None,
                Some(Money::zero(Currency::USD())),
                None,
                None,
            )))
            .unwrap();

        let mut command = ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.venue_order_id(),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from(4),
            None,
            None,
            None,
        );

        match mode {
            "filled" => command.quantity = Some(Quantity::from("0.24")),
            "precision" => command.quantity = Some(Quantity::from("0.251")),
            "maximum" => command.quantity = Some(Quantity::from("2.01")),
            "trigger" => command.trigger_price = Some(Price::from("0.500000")),
            "expiry" => {
                command.params = Some(Params::new([("expiration_time".into(), 0.into())].into()));
            }
            "remaining" => command.quantity = Some(Quantity::from("0.50")),
            "price" => command.price = Some(Price::from("0.000000")),
            "unchanged" => {}
            _ => unreachable!(),
        }

        let result = prepare(&Command::Modify(command), &order, 3, 0, &definition);

        if reason.is_empty() {
            let Ok(Prepared::Decrease {
                request,
                quantity,
                price,
            }) = result
            else {
                panic!("expected an exact decrease")
            };

            assert_eq!(request.reduce_by, Some(FixedPoint(Decimal::new(150, 2))));
            assert_eq!(request.reduce_to, None);
            assert_eq!(
                request.market_ticker.as_deref(),
                Some(definition.id.symbol.as_str())
            );
            assert_eq!(request.exchange_index, 3);
            assert_eq!(quantity, Quantity::from("0.50"));
            assert_eq!(price, Price::from("0.600000"));
        } else {
            assert_eq!(result.err().unwrap().to_string(), reason);
        }
    }

    #[rstest]
    #[case(None, 200, "1.00", Some("1.00"), "0.600000", false)]
    #[case(Some(150), 149, "1.00", Some("1.00"), "0.600000", false)]
    #[case(Some(150), 150, "1.50", Some("0.00"), "0.600000", false)]
    #[case(Some(150), 150, "1.00", Some("1.00"), "0.600000", true)]
    #[case(Some(150), 149, "0.50", Some("0.50"), "0.600000", false)]
    #[case(None, 100, "0.50", Some("0.50"), "0.600000", false)]
    #[case(None, 99, "0.50", Some("0.50"), "0.600000", false)]
    #[case(Some(150), 150, "1.00", Some("1.00"), "0.500000", false)]
    #[case(Some(150), 149, "0.50", None, "0.600000", false)]
    #[case(Some(150), 150, "0.50", None, "0.600000", true)]
    #[case(Some(150), 150, "1.00", None, "0.600000", false)]
    #[case(Some(150), 150, "0.50", Some("0.00"), "0.600000", false)]
    fn partial_terms_need_acknowledgement_and_fresh_progress(
        #[case] acknowledged: Option<u64>,
        #[case] timestamp: u64,
        #[case] qty: &str,
        #[case] remaining: Option<&str>,
        #[case] price: &str,
        #[case] expected: bool,
    ) {
        let result = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id("TEST.KALSHI".into())
            .quantity(Quantity::from(qty))
            .price(Price::from(price))
            .build();

        let command_id = UUID4::new();

        let pending = PendingMutation {
            command_id,
            causation_id: command_id,
            started: UnixNanos::from(100),
            dispatched: true,
            acknowledgement: acknowledged.map(|ts| Acknowledgement {
                timestamp: UnixNanos::from(ts),
                remaining: remaining.map(Quantity::from),
            }),
            terms: Some((Quantity::from("0.50"), Price::from("0.600000"))),
        };

        assert_eq!(
            pending.covered(&result, UnixNanos::from(timestamp)),
            expected
        );
    }

    pub(in crate::execution) fn pending_change() -> (
        Mutation,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let (mut submission, output, _) = submit::tests::pending();
        let order = &mut submission.order;

        let submitted = OrderSubmitted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            "KALSHI-007".into(),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );

        order.apply(OrderEventAny::Submitted(submitted)).unwrap();

        let accepted = OrderAccepted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            VenueOrderId::from("venue-order"),
            "KALSHI-007".into(),
            UUID4::new(),
            UnixNanos::from(2),
            UnixNanos::from(2),
            false,
            None,
        );

        order.apply(OrderEventAny::Accepted(accepted)).unwrap();
        let order = submission.order.clone();
        let id = order.client_order_id();

        let command = ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            id,
            order.venue_order_id(),
            None,
            Some(Price::from("0.500000")),
            None,
            UUID4::new(),
            UnixNanos::from(3),
            None,
            None,
            None,
        );

        {
            let mut state = submission.state.lock().unwrap();
            state.restore(order.clone());
            state.mutations.insert(
                id,
                PendingMutation {
                    command_id: command.command_id,
                    causation_id: command.command_id,
                    started: UnixNanos::from(3),
                    dispatched: false,
                    acknowledgement: None,
                    terms: None,
                },
            );
        }

        let (refresh, _refreshes) = tokio::sync::mpsc::unbounded_channel();

        let mutation = Mutation {
            command: Command::Modify(command),
            order,
            definition: submission.definition.clone(),
            shard: 3,
            subaccount: 0,
            http: submission.http.clone(),
            state: Arc::clone(&submission.state),
            emitter: submission.emitter.clone(),
            ready: Arc::clone(&submission.ready),
            ws_client: submission.ws_client.clone(),
            epoch: (0, 0),
            deadline: Instant::now() + ADMISSION_TIMEOUT,
            refresh,
            cancellation: CancellationToken::new(),
            resolved: AtomicBool::new(false),
        };

        (mutation, output)
    }

    #[rstest]
    #[case::not_sent(true, false)]
    #[case::venue_rejected(false, true)]
    fn only_a_sent_change_stays_recorded_as_dispatched(
        #[case] denied: bool,
        #[case] recorded: bool,
    ) {
        let (mutation, mut output) = pending_change();
        let id = mutation.command.id();
        mutation
            .mark_dispatched(&mut mutation.state.lock().unwrap(), None)
            .unwrap();
        assert!(
            mutation
                .state
                .lock()
                .unwrap()
                .mutations_dispatched
                .contains(&id)
        );

        mutation.resolve_failure("resolved", denied);

        let event = output.try_recv().unwrap();
        assert_eq!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::ModifyDenied(_))),
            denied
        );
        assert_eq!(
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::ModifyRejected(_))
            ),
            !denied
        );
        assert!(output.try_recv().is_err());

        let (dispatched, pending) = {
            let state = mutation.state.lock().unwrap();

            (
                state.mutations_dispatched.contains(&id),
                state.mutations.len(),
            )
        };

        assert_eq!(dispatched, recorded);
        assert_eq!(pending, 0);
    }

    #[rstest]
    fn a_cancel_that_fails_before_its_order_is_admitted_is_denied() {
        let (mut mutation, mut output) = pending_change();
        let order = mutation.order.clone();
        let id = order.client_order_id();

        let cancel = CancelOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            id,
            None,
            mutation.command.id(),
            UnixNanos::from(3),
            None,
            None,
            None,
        );

        mutation.command = Command::Cancel(cancel, None);

        {
            let mut state = mutation.state.lock().unwrap();
            state.orders.remove(&id);
            state.submissions.insert(id);
        }

        mutation.reject_validation("Order was not sent");

        let Ok(ExecutionEvent::Order(OrderEventAny::CancelDenied(denied))) = output.try_recv()
        else {
            panic!("expected a cancel denial")
        };

        assert_eq!(denied.client_order_id, id);
        assert_eq!(
            denied.reason.as_str(),
            "VALIDATION_FAILED: Order was not sent"
        );
        assert_eq!(denied.causation_id, Some(mutation.command.id()));
        assert!(mutation.state.lock().unwrap().mutations.is_empty());
        drop(mutation);
        assert!(output.try_recv().is_err());
    }

    #[rstest]
    fn dropping_a_denied_change_keeps_the_claim_of_its_repeat(
        #[values(false, true)] dispatched: bool,
    ) {
        let (mutation, mut output) = pending_change();
        let id = mutation.order.client_order_id();
        let command_id = mutation.command.id();
        let state = Arc::clone(&mutation.state);

        if dispatched {
            mutation
                .mark_dispatched(&mut state.lock().unwrap(), None)
                .unwrap();
        }

        mutation.reject_validation("Order was not sent");
        let denied = output.try_recv();

        let repeat = PendingMutation {
            command_id,
            causation_id: command_id,
            started: UnixNanos::from(4),
            dispatched: false,
            acknowledgement: None,
            terms: None,
        };

        state.lock().unwrap().mutations.insert(id, repeat);
        drop(mutation);

        assert!(matches!(
            denied,
            Ok(ExecutionEvent::Order(OrderEventAny::ModifyDenied(_)))
        ));
        assert!(output.try_recv().is_err());
        let claimed = state
            .lock()
            .unwrap()
            .mutations
            .get(&id)
            .map(|pending| pending.command_id);
        assert_eq!(claimed, Some(command_id));
    }

    #[tokio::test]
    async fn change_canceled_before_dispatch_is_denied_without_a_write() {
        let (mutation, mut output) = pending_change();
        let order = mutation.order.clone();
        let id = order.client_order_id();
        let state = Arc::clone(&mutation.state);
        mutation.cancellation.cancel();

        mutation.run().await;

        let Ok(ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied))) = output.try_recv()
        else {
            panic!("expected ModifyDenied");
        };

        assert_eq!(denied.client_order_id, id);
        assert_eq!(denied.venue_order_id, order.venue_order_id());
        assert_eq!(
            denied.reason.as_str(),
            "VALIDATION_FAILED: Kalshi change canceled before dispatch"
        );
        assert!(output.try_recv().is_err());
        let state = state.lock().unwrap();
        assert_eq!(state.orders[&id].order.status(), OrderStatus::Accepted);
        assert!(state.mutations.is_empty());
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    mod http_outcomes {
        use std::{collections::HashMap, sync::atomic::AtomicUsize};

        use futures_util::StreamExt;
        use nautilus_testkit::clock::with_clock_hold;
        use serde_json::{Value, json};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            sync::{Notify, Semaphore, mpsc},
            task::JoinSet,
        };

        use super::*;
        use crate::config::KalshiDataClientConfig;

        mod http_request {
            include!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/common/http_request.rs"
            ));
        }

        #[allow(dead_code, reason = "shared key fixtures serve several suites")]
        mod keys {
            include!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/integration/keys.rs"
            ));
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Change {
            Amend,
            Decrease,
            Cancel,
        }

        impl Change {
            fn command(self, order: &OrderAny, command_id: UUID4, now: UnixNanos) -> Command {
                let trader = order.trader_id();
                let strategy = order.strategy_id();
                let instrument = order.instrument_id();
                let id = order.client_order_id();
                let venue = order.venue_order_id();

                match self {
                    Self::Cancel => Command::Cancel(
                        CancelOrder::new(
                            trader, None, strategy, instrument, id, venue, command_id, now, None,
                            None, None,
                        ),
                        None,
                    ),
                    Self::Amend | Self::Decrease => Command::Modify(ModifyOrder::new(
                        trader,
                        None,
                        strategy,
                        instrument,
                        id,
                        venue,
                        (self == Self::Decrease).then(|| Quantity::from("0.50")),
                        (self == Self::Amend).then(|| Price::from("0.500000")),
                        None,
                        command_id,
                        now,
                        None,
                        None,
                        None,
                    )),
                }
            }

            fn terms(self) -> Option<(Quantity, Price)> {
                match self {
                    Self::Amend => Some((Quantity::from("1.25"), Price::from("0.500000"))),
                    Self::Decrease => Some((Quantity::from("0.50"), Price::from("0.600000"))),
                    Self::Cancel => None,
                }
            }

            fn assert_wire(self, (line, body): (String, Vec<u8>), order: &OrderAny) {
                let ticker = order.instrument_id().symbol.to_string();
                let fixtures: Value =
                    serde_json::from_str(include_str!("../../test_data/rest_requests.json"))
                        .unwrap();
                let (path, expected) = match self {
                    Self::Amend => {
                        let mut expected = fixtures["native_amend"].clone();
                        expected["ticker"] = ticker.into();
                        expected["exchange_index"] = 2.into();
                        (
                            "POST /portfolio/events/orders/native-1/amend?subaccount=0 HTTP/1.1"
                                .into(),
                            expected,
                        )
                    }
                    Self::Decrease => {
                        let mut expected = fixtures["native_decrease"].clone();
                        expected["market_ticker"] = ticker.into();
                        expected["exchange_index"] = 2.into();
                        (
                            "POST /portfolio/events/orders/native-1/decrease?subaccount=0 HTTP/1.1"
                                .into(),
                            expected,
                        )
                    }
                    Self::Cancel => (
                        format!(
                            "DELETE /portfolio/events/orders/native-1?subaccount=0&exchange_index=2&market_ticker={ticker} HTTP/1.1"
                        ),
                        Value::Null,
                    ),
                };
                assert_eq!(line, path);

                if self == Self::Cancel {
                    assert!(body.is_empty());
                } else {
                    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
                }
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Reply {
            Empty,
            Held,
            Short,
            Gzip,
            Json,
            Invalid,
            Unavailable,
            Lost,
            Timeout,
            MalformedSuccess,
        }

        impl Reply {
            fn rejects(self, change: Change) -> bool {
                match self {
                    Self::Empty | Self::Json | Self::Invalid => true,
                    Self::Held | Self::Short | Self::Gzip => change != Change::Cancel,
                    Self::Unavailable | Self::Lost | Self::Timeout | Self::MalformedSuccess => {
                        false
                    }
                }
            }

            fn response(self) -> String {
                let (status, length, encoding, body) = match self {
                    Self::Empty => (429, 0, "", ""),
                    Self::Held => (429, 2, "", ""),
                    Self::Short => (429, 5, "", "x"),
                    Self::Gzip => (429, 1, "Content-Encoding: gzip\r\n", "x"),
                    Self::Json => {
                        let body = r#"{"error":{"code":"too_many_requests"}}"#;
                        (429, body.len(), "", body)
                    }
                    Self::Invalid => (429, 1, "", "{"),
                    Self::Unavailable => {
                        let body = r#"{"error":{"code":"invalid_order"}}"#;
                        (503, body.len(), "", body)
                    }
                    Self::MalformedSuccess => (200, 1, "", "{"),
                    Self::Lost | Self::Timeout => return String::new(),
                };
                format!(
                    "HTTP/1.1 {status} Response\r\nContent-Length: {length}\r\n{encoding}Connection: close\r\n\r\n{body}"
                )
            }
        }

        struct ReplyGate {
            release: Semaphore,
            sent: Notify,
            done: CancellationToken,
        }

        async fn serve(
            listener: TcpListener,
            reply: Reply,
            gate: Arc<ReplyGate>,
            writes: mpsc::UnboundedSender<(String, Vec<u8>)>,
        ) {
            let mut fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            fixtures["limits"]["write"] = json!({"refill_rate": 1, "bucket_capacity": 200});
            fixtures["limits"]["grants"] = json!([]);
            fixtures["costs"] = json!({"default_cost": 100, "endpoint_costs": []});
            let mut connections = JoinSet::new();

            loop {
                tokio::select! {
                    biased;
                    accepted = listener.accept() => {
                        let (mut stream, _) = accepted.unwrap();
                        let gate = Arc::clone(&gate);
                        let writes = writes.clone();
                        let limits = fixtures["limits"].to_string();
                        let costs = fixtures["costs"].to_string();
                        connections.spawn(async move {
                            let headers = http_request::read_headers(&mut stream).await;
                            let line = headers.lines().next().unwrap();
                            let discovery = match line {
                                "GET /account/limits HTTP/1.1" => Some(limits),
                                "GET /account/endpoint_costs HTTP/1.1" => Some(costs),
                                _ => None,
                            };

                            if let Some(body) = discovery {
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                stream.write_all(response.as_bytes()).await.unwrap();
                                stream.shutdown().await.unwrap();
                                return;
                            }

                            let length = headers.lines().find_map(|line| {
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                                    .map(|value| value.trim().parse::<usize>().unwrap())
                            }).unwrap_or(0);
                            let mut body = vec![0; length];
                            stream.read_exact(&mut body).await.unwrap();
                            writes.send((line.to_owned(), body)).unwrap();

                            tokio::select! {
                                permit = gate.release.acquire() => permit.unwrap().forget(),
                                () = gate.done.cancelled() => return,
                            }
                            stream.write_all(reply.response().as_bytes()).await.unwrap();
                            gate.sent.notify_one();

                            if matches!(reply, Reply::Held | Reply::Timeout) {
                                gate.done.cancelled().await;
                            } else {
                                stream.shutdown().await.unwrap();
                            }
                        });
                    }
                    Some(result) = connections.join_next() => result.unwrap(),
                    () = gate.done.cancelled() => break,
                }
            }

            while let Some(result) = connections.join_next().await {
                result.unwrap();
            }
        }

        #[rstest]
        #[tokio::test]
        async fn single_mutation_http_outcome(
            #[values(Change::Amend, Change::Decrease, Change::Cancel)] change: Change,
            #[values(
                Reply::Empty,
                Reply::Held,
                Reply::Short,
                Reply::Gzip,
                Reply::Json,
                Reply::Invalid,
                Reply::Unavailable,
                Reply::Lost,
                Reply::Timeout,
                Reply::MalformedSuccess
            )]
            reply: Reply,
        ) {
            check_outcome(change, reply, false).await;
        }

        #[rstest]
        #[tokio::test]
        async fn single_cancel_429_after_full_fill() {
            check_outcome(Change::Cancel, Reply::Empty, true).await;
        }

        async fn check_outcome(change: Change, reply: Reply, terminal_first: bool) {
            let timed =
                reply == Reply::Timeout || (change == Change::Cancel && reply == Reply::Held);

            let outcome = Box::pin(async {
                let (mut submission, mut output, mut refreshes) =
                    submit::tests::pending_with_id("native-change");
                let id = submission.order.client_order_id();
                assert_eq!(submission.order.order_side(), OrderSide::Buy);
                let venue_id = VenueOrderId::from("native-1");
                let accepted = {
                    let mut state = submission.state.lock().unwrap();
                    state
                        .ledger
                        .refresh(Decimal::new(10_001, 4), HashMap::new())
                        .unwrap();
                    state
                        .submit(
                            &mut submission.order,
                            Decimal::new(75, 2),
                            None,
                            &submission.emitter,
                            Some(submission.command_id),
                        )
                        .unwrap();
                    let accepted_at = get_atomic_clock_realtime().get_time_ns();
                    state
                        .acknowledge(
                            id,
                            venue_id,
                            accepted_at,
                            Decimal::ZERO,
                            &submission.emitter,
                            Some(submission.command_id),
                        )
                        .unwrap();
                    state.orders[&id].order.clone()
                };
                assert!(matches!(
                    output.try_recv().unwrap(),
                    ExecutionEvent::Account(_)
                ));
                assert!(matches!(
                    output.try_recv().unwrap(),
                    ExecutionEvent::Order(OrderEventAny::Submitted(_))
                ));
                assert!(matches!(
                    output.try_recv().unwrap(),
                    ExecutionEvent::Order(OrderEventAny::Accepted(_))
                ));
                assert!(output.is_empty());

                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

                let deadline_secs = if timed { 2 } else { 30 };
                let command_id = UUID4::new();
                let config = KalshiDataClientConfig {
                    api_key_id: Some(format!("mutation-{command_id}").into()),
                    private_key: Some(keys::rsa_pkcs8().into()),
                    base_url_http: Some(
                        format!("http://{}", listener.local_addr().unwrap()).into(),
                    ),
                    base_url_ws: Some(
                        format!("ws://{}/ws", ws_listener.local_addr().unwrap()).into(),
                    ),
                    http_timeout_secs: deadline_secs,
                    ..Default::default()
                };

                let ws_peer = tokio::spawn(async move {
                    let (stream, _) = ws_listener.accept().await.unwrap();
                    let mut peer = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while peer.next().await.is_some() {}
                });
                let gate = Arc::new(ReplyGate {
                    release: Semaphore::new(0),
                    sent: Notify::new(),
                    done: CancellationToken::new(),
                });
                let (writes, mut wire) = mpsc::unbounded_channel();
                let peer = tokio::spawn(serve(listener, reply, Arc::clone(&gate), writes));
                let http = KalshiHttpClient::new_authenticated(&config).unwrap();
                let (ws_client, _ws_events) = KalshiWebSocketClient::new(config).unwrap();
                ws_client.connect().await.unwrap();
                let epoch = ws_client.connection_epoch().unwrap();
                http.refresh_quota().await.unwrap();

                let now = get_atomic_clock_realtime().get_time_ns();
                let command = change.command(&accepted, command_id, now);
                {
                    let mut state = submission.state.lock().unwrap();
                    state.epoch = Some(epoch);
                    state.mutations.insert(
                        id,
                        PendingMutation {
                            command_id,
                            causation_id: command_id,
                            started: now,
                            dispatched: false,
                            acknowledgement: None,
                            terms: None,
                        },
                    );
                }
                submission.ready.store(true, Ordering::Release);
                let mutation = Mutation {
                    command,
                    order: accepted.clone(),
                    definition: submission.definition.clone(),
                    shard: 2,
                    subaccount: 0,
                    http: http.clone(),
                    state: Arc::clone(&submission.state),
                    emitter: submission.emitter.clone(),
                    ready: Arc::clone(&submission.ready),
                    ws_client: ws_client.clone(),
                    epoch,
                    deadline: Instant::now() + ADMISSION_TIMEOUT,
                    refresh: submission.refresh.clone(),
                    cancellation: CancellationToken::new(),
                    resolved: AtomicBool::new(false),
                };

                let mut task = tokio::spawn(mutation.run());
                tokio::select! {
                    request = wire.recv() => change.assert_wire(request.unwrap(), &accepted),
                    result = &mut task => panic!("mutation exited before the write: {result:?}"),
                }
                assert!(!submission.ready.load(Ordering::Acquire));
                assert_working_order(&submission.state.lock().unwrap(), &accepted);
                assert_pending(&submission.state.lock().unwrap(), id, command_id, change);
                assert!(output.is_empty());

                if terminal_first {
                    apply_full_fill(&submission, &accepted);
                    let ExecutionEvent::Order(OrderEventAny::Filled(fill)) =
                        output.try_recv().unwrap()
                    else {
                        panic!("expected the terminal fill");
                    };
                    assert_eq!(fill.trade_id.as_str(), "fill-a");
                    assert_eq!(fill.last_qty, Quantity::from("1.25"));
                    assert_eq!(fill.last_px, Price::from("0.600000"));
                    assert_eq!(fill.commission.unwrap().as_decimal(), Decimal::new(1, 4));
                    assert!(output.is_empty());
                    assert_terminal(&submission, &accepted);
                }

                gate.release.add_permits(1);
                gate.sent.notified().await;

                if timed {
                    let tick = Duration::from_millis(1);
                    let deadline = Duration::from_secs(deadline_secs);
                    tokio::time::advance(deadline.checked_sub(tick).unwrap()).await;
                    assert!(futures_util::poll!(&mut task).is_pending());
                    tokio::time::advance(tick * 2).await;
                }
                let task = async {
                    tokio::select! {
                        biased;
                        extra = wire.recv() => panic!("unexpected additional HTTP write: {extra:?}"),
                        result = task => result.unwrap(),
                    }
                };

                if reply == Reply::Held && change != Change::Cancel {
                    tokio::time::timeout(Duration::from_secs(5), task)
                        .await
                        .expect("missing POST outcome with final 429 headers and the body held");
                } else {
                    task.await;
                }

                if terminal_first {
                    assert_terminal(&submission, &accepted);
                } else {
                    let state = submission.state.lock().unwrap();
                    assert_working_order(&state, &accepted);

                    if reply.rejects(change) {
                        let ExecutionEvent::Order(event) =
                            output.try_recv().expect("missing 429 rejection")
                        else {
                            panic!("expected an order event");
                        };

                        match change {
                            Change::Amend | Change::Decrease => {
                                assert!(matches!(event, OrderEventAny::ModifyRejected(_)));
                            }
                            Change::Cancel => {
                                assert!(matches!(event, OrderEventAny::CancelRejected(_)));
                            }
                        }
                        let event = event.into_boxed();
                        assert_eq!(event.trader_id(), accepted.trader_id());
                        assert_eq!(event.strategy_id(), accepted.strategy_id());
                        assert_eq!(event.instrument_id(), accepted.instrument_id());
                        assert_eq!(event.client_order_id(), id);
                        assert_eq!(event.venue_order_id(), Some(venue_id));
                        assert_eq!(event.account_id(), Some(submission.emitter.account_id()));
                        assert_eq!(event.reason().unwrap().as_str(), "rate limited (HTTP 429)");
                        assert_eq!(event.causation_id(), Some(command_id));
                        assert_eq!(event.ts_event(), accepted.ts_last());
                        assert!(event.ts_init() >= event.ts_event());
                        assert!(!event.reconciliation());
                        assert!(!state.mutations.contains_key(&id));
                    } else {
                        assert_pending(&state, id, command_id, change);
                        assert!(state.check_amendments(&[]).is_err());
                    }
                }
                assert!(output.is_empty());
                assert!(matches!(
                    refreshes.try_recv().unwrap(),
                    PrivateStreamCommand::Refresh
                ));
                assert!(refreshes.is_empty());
                assert!(
                    submission
                        .state
                        .lock()
                        .unwrap()
                        .mutations_dispatched
                        .contains(&command_id)
                );
                assert!(!submission.ready.load(Ordering::Acquire));

                let ticker = accepted.instrument_id().symbol.to_string();
                tokio::spawn(assert_one_charge(http, ticker)).await.unwrap();
                gate.done.cancel();
                peer.await.unwrap();
                assert!(wire.is_empty(), "unexpected additional HTTP write");

                if timed {
                    tokio::time::resume();
                }

                ws_client.stop().await.unwrap();
                ws_peer.await.unwrap();
            });

            if timed {
                tokio::time::pause();
                with_clock_hold("single mutation HTTP deadline", outcome).await;
            } else {
                tokio::time::timeout(Duration::from_secs(15), outcome)
                    .await
                    .expect("single mutation case exceeded its watchdog");
            }
        }

        fn assert_pending(
            state: &PrivateState,
            id: ClientOrderId,
            command_id: UUID4,
            change: Change,
        ) {
            let pending = &state.mutations[&id];
            assert_eq!(pending.command_id, command_id);
            assert!(pending.dispatched);
            assert!(pending.acknowledgement.is_none());
            assert_eq!(pending.terms, change.terms());
            assert!(state.mutations_dispatched.contains(&command_id));
        }

        fn assert_working_order(state: &PrivateState, accepted: &OrderAny) {
            let current = &state.orders[&accepted.client_order_id()].order;
            assert_eq!(current.status(), OrderStatus::Accepted);
            assert_eq!(current.quantity(), Quantity::from("1.25"));
            assert_eq!(current.price(), Some(Price::from("0.600000")));
            assert_eq!(current.filled_qty(), Quantity::from("0.00"));
            assert_eq!(current.leaves_qty(), Quantity::from("1.25"));
            assert_eq!(current.venue_order_id(), accepted.venue_order_id());
            let balance = state.ledger.balance().unwrap();
            assert_eq!(balance.total.as_decimal(), Decimal::new(10_001, 4));
            assert_eq!(balance.locked.as_decimal(), Decimal::new(75, 2));
            assert_eq!(balance.free.as_decimal(), Decimal::new(2_501, 4));
        }

        async fn assert_one_charge(http: KalshiHttpClient, ticker: String) {
            let checks = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&checks);
            let http = http.with_dispatch_check(CancellationToken::new(), move || {
                observed.fetch_add(1, Ordering::Relaxed);
                false
            });
            let query = AccountQuery {
                subaccount: 0,
                exchange_index: 2,
            };
            let first = http.cancel_order_for_market("probe-one", &query, Some(&ticker));
            tokio::pin!(first);
            assert!(
                matches!(
                    futures_util::poll!(first.as_mut()),
                    std::task::Poll::Ready(Err(KalshiHttpError::Canceled { dispatched: false }))
                ),
                "one write charge must leave one probe available"
            );
            let second = http.cancel_order_for_market("probe-two", &query, Some(&ticker));
            tokio::pin!(second);
            assert!(futures_util::poll!(second.as_mut()).is_pending());
            assert_eq!(checks.load(Ordering::Relaxed), 1);
        }

        fn apply_full_fill(submission: &submit::Submission, accepted: &OrderAny) {
            let fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            let created =
                jiff::Timestamp::from_nanosecond(i128::from(accepted.ts_last().as_u64())).unwrap();
            let filled_at = jiff::Timestamp::from_nanosecond(created.as_nanosecond() + 1).unwrap();
            let ticker = accepted.instrument_id().symbol.to_string();

            let mut source = fixtures["order"]["order"].clone();
            for (key, value) in [
                ("order_id", json!("native-1")),
                ("client_order_id", json!("native-change")),
                ("ticker", json!(ticker)),
                ("exchange_index", json!(2)),
                ("book_side", json!("bid")),
                ("outcome_side", json!("yes")),
                ("status", json!("executed")),
                ("yes_price_dollars", json!("0.600000")),
                ("no_price_dollars", json!("0.400000")),
                ("initial_count_fp", json!("1.25")),
                ("fill_count_fp", json!("1.25")),
                ("remaining_count_fp", json!("0.00")),
                ("created_time", json!(created.to_string())),
                ("last_update_time", json!(filled_at.to_string())),
            ] {
                source[key] = value;
            }
            let source = serde_json::from_value(source).unwrap();

            let mut fill = fixtures["fills"]["fills"][0].clone();
            for (key, value) in [
                ("order_id", json!("native-1")),
                ("ticker", json!(ticker)),
                ("market_ticker", json!(ticker)),
                ("exchange_index", json!(2)),
                ("book_side", json!("bid")),
                ("outcome_side", json!("yes")),
                ("yes_price_dollars", json!("0.600000")),
                ("no_price_dollars", json!("0.400000")),
                ("count_fp", json!("1.25")),
                ("fee_cost", json!("0.0001")),
                ("created_time", json!(filled_at.to_string())),
                ("ts", json!(filled_at.as_second())),
            ] {
                fill[key] = value;
            }
            let report = reports::fill(
                &serde_json::from_value(fill).unwrap(),
                &submission.definition,
                submission.emitter.account_id(),
                &source,
                get_atomic_clock_realtime().get_time_ns(),
            )
            .unwrap();
            let mut state = submission.state.lock().unwrap();
            state
                .positions
                .insert(submission.definition.id, Decimal::ZERO);
            let ts_init = report.ts_init;
            let plan = state
                .plan_order(
                    &source,
                    &[report],
                    &submission.definition,
                    &submission.emitter,
                    ts_init,
                )
                .unwrap()
                .unwrap();
            state.apply_plans(vec![plan], &submission.emitter).unwrap();
        }

        fn assert_terminal(submission: &submit::Submission, accepted: &OrderAny) {
            let state = submission.state.lock().unwrap();
            let id = accepted.client_order_id();
            let order = &state.orders[&id].order;
            assert_eq!(order.status(), OrderStatus::Filled);
            assert_eq!(order.filled_qty(), Quantity::from("1.25"));
            assert_eq!(order.leaves_qty(), Quantity::from("0.00"));
            assert_eq!(order.venue_order_id(), accepted.venue_order_id());
            assert_eq!(
                state.positions[&order.instrument_id()],
                Decimal::new(125, 2)
            );
            assert!(!state.mutations.contains_key(&id));
            assert_eq!(
                state.ledger.balance().unwrap().locked.as_decimal(),
                Decimal::ZERO
            );
        }
    }
}
