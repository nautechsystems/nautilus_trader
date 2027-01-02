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

//! Trading API response dispatch for the Binance Futures adapter.
//!
//! Maps responses from the WebSocket Trading API (order accepted, rejected,
//! canceled, modified) into Nautilus order events. Accepted/canceled/modified
//! responses only clear the pending-request state because the corresponding
//! order events arrive via the user data stream. Rejections emit events
//! directly since the stream never reports them.

use dashmap::DashMap;
use nautilus_core::{UUID4, time::AtomicTime};
use nautilus_live::{ExecutionEventEmitter, execution::failure::CommandFailure};
use nautilus_model::{
    events::{OrderCancelRejected, OrderEventAny, OrderModifyRejected, OrderRejected},
    identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId, VenueOrderId},
};

use super::messages::BinanceFuturesWsTradingMessage;
use crate::common::{
    consts::BINANCE_GTX_ORDER_REJECT_CODE,
    dispatch::WsDispatchState,
    failure::{classify_venue_failure, sanitize_reason},
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingModify {
    pub(crate) command_id: UUID4,
    pub(crate) client_order_id: ClientOrderId,
    pub(crate) venue_order_id: Option<VenueOrderId>,
    pub(crate) strategy_id: StrategyId,
    pub(crate) instrument_id: InstrumentId,
}

pub(crate) fn dispatch_ws_trading_message(
    msg: BinanceFuturesWsTradingMessage,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    clock: &'static AtomicTime,
    dispatch_state: &WsDispatchState,
    pending_modifies: &DashMap<String, PendingModify>,
) {
    match msg {
        BinanceFuturesWsTradingMessage::OrderAccepted {
            request_id,
            response,
        } => {
            dispatch_state.pending_requests.remove(&request_id);
            log::debug!(
                "WS order accepted: request_id={request_id}, order_id={}",
                response.order_id
            );
            // OrderAccepted event comes from user data stream (ORDER_TRADE_UPDATE)
        }
        BinanceFuturesWsTradingMessage::OrderRejected {
            request_id,
            status,
            code,
            msg,
        } => {
            log::debug!(
                "WS order rejected: request_id={request_id}, status={status}, code={code}, msg={msg}"
            );

            if let Some((_, pending)) = dispatch_state.pending_requests.remove(&request_id) {
                let code_i64 = i64::from(code);
                let reason = format!("code={code}: {msg}");

                match classify_venue_failure(Some(code_i64), Some(status), &reason) {
                    CommandFailure::Ambiguous(_) => {
                        log::warn!(
                            "Ambiguous WS submit failure for {}, awaiting reconciliation: {reason}",
                            pending.client_order_id,
                        );
                        return;
                    }
                    CommandFailure::NotSent(_) | CommandFailure::VenueRejected(_) => {}
                }

                // Clone to drop the DashMap read guard before cleanup_terminal
                let identity = dispatch_state
                    .order_identities
                    .get(&pending.client_order_id)
                    .map(|r| r.clone());

                if let Some(identity) = identity {
                    let due_post_only = code_i64 == BINANCE_GTX_ORDER_REJECT_CODE;
                    let ts_now = clock.get_time_ns();
                    let rejected = OrderRejected::new(
                        emitter.trader_id(),
                        identity.strategy_id,
                        identity.instrument_id,
                        pending.client_order_id,
                        account_id,
                        ustr::Ustr::from(&sanitize_reason(&reason)),
                        UUID4::new(),
                        ts_now,
                        ts_now,
                        false,
                        due_post_only,
                        pending.command_id,
                    );
                    dispatch_state.cleanup_terminal(pending.client_order_id);
                    emitter.send_order_event(OrderEventAny::Rejected(rejected));
                } else {
                    log::warn!(
                        "No order identity for {}, cannot emit OrderRejected",
                        pending.client_order_id
                    );
                }
            } else {
                log::warn!("No pending request for {request_id}, cannot emit OrderRejected");
            }
        }
        BinanceFuturesWsTradingMessage::OrderCanceled {
            request_id,
            response,
        } => {
            dispatch_state.pending_requests.remove(&request_id);
            log::debug!(
                "WS order canceled: request_id={request_id}, order_id={}",
                response.order_id
            );
            // OrderCanceled event comes from user data stream (ORDER_TRADE_UPDATE)
        }
        BinanceFuturesWsTradingMessage::CancelRejected {
            request_id,
            status,
            code,
            msg,
        } => {
            log::debug!(
                "WS cancel rejected: request_id={request_id}, status={status}, code={code}, msg={msg}"
            );

            if let Some((_, pending)) = dispatch_state.pending_requests.remove(&request_id) {
                let reason = format!("code={code}: {msg}");

                match classify_venue_failure(Some(i64::from(code)), Some(status), &reason) {
                    CommandFailure::Ambiguous(_) => {
                        log::warn!(
                            "Ambiguous WS cancel failure for {}, awaiting reconciliation: {reason}",
                            pending.client_order_id,
                        );
                        return;
                    }
                    CommandFailure::NotSent(_) | CommandFailure::VenueRejected(_) => {}
                }

                if let Some(identity) = dispatch_state
                    .order_identities
                    .get(&pending.client_order_id)
                {
                    let ts_now = clock.get_time_ns();

                    let rejected = OrderCancelRejected::new(
                        emitter.trader_id(),
                        identity.strategy_id,
                        identity.instrument_id,
                        pending.client_order_id,
                        ustr::Ustr::from(&sanitize_reason(&reason)),
                        UUID4::new(),
                        ts_now,
                        ts_now,
                        false,
                        pending.venue_order_id,
                        Some(account_id),
                        pending.command_id,
                    );

                    emitter.send_order_event(OrderEventAny::CancelRejected(rejected));
                }
            }
        }
        BinanceFuturesWsTradingMessage::OrderModified {
            request_id,
            response,
        } => {
            pending_modifies.remove(&request_id);
            log::debug!(
                "WS order modified: request_id={request_id}, order_id={}",
                response.order_id
            );
            // OrderUpdated event comes from user data stream (ORDER_TRADE_UPDATE)
        }
        BinanceFuturesWsTradingMessage::ModifyRejected {
            request_id,
            status,
            code,
            msg,
        } => {
            log::debug!(
                "WS modify rejected: request_id={request_id}, status={status}, code={code}, msg={msg}"
            );

            if let Some((_, pending)) = pending_modifies.remove(&request_id) {
                let reason = format!("code={code}: {msg}");

                match classify_venue_failure(Some(i64::from(code)), Some(status), &reason) {
                    CommandFailure::Ambiguous(_) => {
                        log::warn!(
                            "Ambiguous WS modify failure for {}, awaiting reconciliation: {reason}",
                            pending.client_order_id,
                        );
                        return;
                    }
                    CommandFailure::NotSent(_) | CommandFailure::VenueRejected(_) => {}
                }

                let ts_now = clock.get_time_ns();

                let rejected = OrderModifyRejected::new(
                    emitter.trader_id(),
                    pending.strategy_id,
                    pending.instrument_id,
                    pending.client_order_id,
                    ustr::Ustr::from(&sanitize_reason(&reason)),
                    UUID4::new(),
                    ts_now,
                    ts_now,
                    false,
                    pending.venue_order_id,
                    Some(account_id),
                    Some(pending.command_id),
                );

                emitter.send_order_event(OrderEventAny::ModifyRejected(rejected));
            }
        }
        BinanceFuturesWsTradingMessage::RequestFailed { request_id, msg } => {
            dispatch_state.pending_requests.remove(&request_id);
            pending_modifies.remove(&request_id);
            log::warn!(
                "WS trading request failed without structured venue response: request_id={request_id}, {msg}"
            );
        }
        BinanceFuturesWsTradingMessage::Connected => {
            log::debug!("WS trading API connected");
        }
        BinanceFuturesWsTradingMessage::Reconnected => {
            log::info!("WS trading API reconnected");
        }
        BinanceFuturesWsTradingMessage::Error(err) => {
            log::error!("WS trading API error: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use nautilus_common::messages::ExecutionEvent;
    use nautilus_core::time::get_atomic_clock_realtime;
    use nautilus_model::{
        enums::{AccountType, OrderSide, OrderType},
        identifiers::{ClientOrderId, InstrumentId, StrategyId, TraderId, VenueOrderId},
        types::Quantity,
    };
    use rstest::rstest;

    use super::*;
    use crate::common::{
        consts::{BINANCE_STATUS_UNKNOWN_CODE, BINANCE_UNEXPECTED_RESPONSE_CODE},
        dispatch::{OrderIdentity, PendingOperation, PendingRequest},
    };

    #[rstest]
    #[case::definite(-2011, false)]
    #[case::unexpected_response(-1006, true)]
    #[case::status_unknown(-1007, true)]
    fn test_dispatch_ws_trading_message_emits_cancel_rejected_and_clears_pending_request(
        #[case] code: i32,
        #[case] ambiguous: bool,
    ) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let dispatch_state = create_tracked_dispatch_state(
            ClientOrderId::from("TEST"),
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        );
        dispatch_state
            .cancels_unresolved
            .insert(ClientOrderId::from("TEST"));
        dispatch_state.pending_requests.insert(
            "req-cancel".to_string(),
            PendingRequest {
                command_id: None,
                client_order_id: ClientOrderId::from("TEST"),
                venue_order_id: Some(VenueOrderId::from("12345")),
                operation: PendingOperation::Cancel,
                cancel_identity: None,
            },
        );

        dispatch_ws_trading_message(
            BinanceFuturesWsTradingMessage::CancelRejected {
                request_id: "req-cancel".to_string(),
                status: 400,
                code,
                msg: "Unknown order sent".to_string(),
            },
            &emitter,
            AccountId::from("BINANCE-001"),
            clock,
            &dispatch_state,
            &DashMap::new(),
        );

        assert!(dispatch_state.pending_requests.get("req-cancel").is_none());

        assert!(
            dispatch_state
                .cancels_unresolved
                .contains(&ClientOrderId::from("TEST"))
        );

        if ambiguous {
            assert!(rx.try_recv().is_err());
            return;
        }

        match rx
            .try_recv()
            .expect("Cancel rejection event should be emitted")
        {
            ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
                assert_eq!(event.client_order_id, ClientOrderId::from("TEST"));
                assert_eq!(event.account_id, Some(AccountId::from("BINANCE-001")));
                assert!(event.reason.contains("code=-2011"));
            }
            other => panic!("Expected CancelRejected event, was {other:?}"),
        }
    }

    #[rstest]
    fn test_dispatch_ws_trading_message_definite_submit_rejection_emits_order_rejected() {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client_order_id = ClientOrderId::from("TEST");
        let dispatch_state = create_tracked_dispatch_state(
            client_order_id,
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        );
        dispatch_state.pending_requests.insert(
            "req-submit".to_string(),
            PendingRequest {
                command_id: None,
                client_order_id,
                venue_order_id: None,
                operation: PendingOperation::Place,
                cancel_identity: None,
            },
        );

        dispatch_ws_trading_message(
            BinanceFuturesWsTradingMessage::OrderRejected {
                request_id: "req-submit".to_string(),
                status: 400,
                code: BINANCE_GTX_ORDER_REJECT_CODE as i32,
                msg: "Post only order will be rejected".to_string(),
            },
            &emitter,
            AccountId::from("BINANCE-001"),
            clock,
            &dispatch_state,
            &DashMap::new(),
        );

        assert!(dispatch_state.pending_requests.get("req-submit").is_none());
        assert!(
            dispatch_state
                .order_identities
                .get(&client_order_id)
                .is_none()
        );

        match rx
            .try_recv()
            .expect("OrderRejected event should be emitted")
        {
            ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.account_id, AccountId::from("BINANCE-001"));
                assert!(event.reason.contains("code=-5022"));
                assert!(event.due_post_only);
            }
            other => panic!("Expected OrderRejected event, was {other:?}"),
        }
    }

    #[rstest]
    #[case(
        BINANCE_UNEXPECTED_RESPONSE_CODE,
        "An unexpected response was received from the message bus"
    )]
    #[case(
        BINANCE_STATUS_UNKNOWN_CODE,
        "Timeout waiting for response from backend server"
    )]
    fn test_dispatch_ws_trading_message_unknown_status_keeps_order_registered(
        #[case] code: i64,
        #[case] msg: &str,
    ) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client_order_id = ClientOrderId::from("TEST");
        let dispatch_state = create_tracked_dispatch_state(
            client_order_id,
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        );
        dispatch_state.pending_requests.insert(
            "req-submit".to_string(),
            PendingRequest {
                command_id: None,
                client_order_id,
                venue_order_id: None,
                operation: PendingOperation::Place,
                cancel_identity: None,
            },
        );

        dispatch_ws_trading_message(
            BinanceFuturesWsTradingMessage::OrderRejected {
                request_id: "req-submit".to_string(),
                status: 400,
                code: code as i32,
                msg: msg.to_string(),
            },
            &emitter,
            AccountId::from("BINANCE-001"),
            clock,
            &dispatch_state,
            &DashMap::new(),
        );

        assert!(dispatch_state.pending_requests.get("req-submit").is_none());
        assert!(
            dispatch_state
                .order_identities
                .get(&client_order_id)
                .is_some()
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::accepted(
        BinanceFuturesWsTradingMessage::OrderModified {
            request_id: "req-modify".to_string(),
            response: serde_json::from_str(include_str!(
                "../../../../test_data/futures/http_json/order_response.json"
            )).unwrap(),
        },
        false,
    )]
    #[case::rejected(
        BinanceFuturesWsTradingMessage::ModifyRejected {
            request_id: "req-modify".to_string(),
            status: 400,
            code: -5047,
            msg: "The original order is not a reduce-only order".to_string(),
        },
        true,
    )]
    #[case::failed(
        BinanceFuturesWsTradingMessage::RequestFailed {
            request_id: "req-modify".to_string(),
            msg: "Connection lost before response received".to_string(),
        },
        false,
    )]
    fn test_dispatch_ws_trading_message_clears_pending_modify(
        #[case] message: BinanceFuturesWsTradingMessage,
        #[case] rejected: bool,
    ) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let dispatch_state = WsDispatchState::default();

        let pending = PendingModify {
            command_id: UUID4::new(),
            client_order_id: ClientOrderId::from("TEST"),
            venue_order_id: Some(VenueOrderId::from("12345")),
            strategy_id: StrategyId::from("TESTER-001"),
            instrument_id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        };

        let pending_modifies = DashMap::from_iter([
            ("req-modify".to_string(), pending),
            ("other-modify".to_string(), pending),
        ]);

        dispatch_ws_trading_message(
            message,
            &emitter,
            AccountId::from("BINANCE-001"),
            clock,
            &dispatch_state,
            &pending_modifies,
        );

        assert_eq!(pending_modifies.len(), 1);
        assert!(pending_modifies.contains_key("other-modify"));
        assert!(dispatch_state.order_identities.is_empty());

        if rejected {
            let message = rx
                .try_recv()
                .expect("Modify rejection event should be emitted");

            let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) = message else {
                panic!("Expected ModifyRejected event, was {message:?}");
            };

            assert_eq!(event.client_order_id, pending.client_order_id);
            assert_eq!(event.strategy_id, pending.strategy_id);
            assert_eq!(event.instrument_id, pending.instrument_id);
            assert_eq!(event.venue_order_id, pending.venue_order_id);
            assert_eq!(event.account_id, Some(AccountId::from("BINANCE-001")));
            assert_eq!(event.causation_id, Some(pending.command_id));
            assert_eq!(
                event.reason,
                "code=-5047: The original order is not a reduce-only order"
            );
        }

        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
    }

    fn create_test_emitter(
        clock: &'static AtomicTime,
    ) -> (
        ExecutionEventEmitter,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TESTER-001"),
            AccountId::from("BINANCE-001"),
            AccountType::Margin,
            None,
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(tx);
        (emitter, rx)
    }

    fn create_tracked_dispatch_state(
        client_order_id: ClientOrderId,
        instrument_id: InstrumentId,
    ) -> WsDispatchState {
        let dispatch_state = WsDispatchState::default();
        dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id: StrategyId::from("TEST-STRATEGY"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                price: None,
                quantity: Quantity::from("1"),
                is_quote_quantity: false,
                venue_position_id: None,
            },
        );
        dispatch_state
    }
}
