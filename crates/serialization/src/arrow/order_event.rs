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

use std::collections::HashMap;

use arrow::{datatypes::Schema, error::ArrowError, record_batch::RecordBatch};
use nautilus_model::events::{
    OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled, OrderDenied,
    OrderEmulated, OrderExpired, OrderFillVoided, OrderFilled, OrderInitialized, OrderModifyDenied,
    OrderModifyRejected, OrderPendingCancel, OrderPendingUpdate, OrderRejected, OrderReleased,
    OrderSubmitted, OrderTriggered, OrderUpdated,
};

use super::{
    ArrowSchemaProvider, DecodeTypedFromRecordBatch, EncodeToRecordBatch, EncodingError,
    json::{JsonFieldSpec, decode_batch, encode_batch, instrument_metadata, schema_for_type},
};

const ORDER_INITIALIZED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("order_side", false),
    JsonFieldSpec::utf8("order_type", false),
    JsonFieldSpec::utf8("quantity", false),
    JsonFieldSpec::utf8("time_in_force", false),
    JsonFieldSpec::boolean("post_only", false),
    JsonFieldSpec::boolean("reduce_only", false),
    JsonFieldSpec::boolean("quote_quantity", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::utf8("price", true),
    JsonFieldSpec::utf8("trigger_price", true),
    JsonFieldSpec::utf8("trigger_type", true),
    JsonFieldSpec::utf8("limit_offset", true),
    JsonFieldSpec::utf8("trailing_offset", true),
    JsonFieldSpec::utf8("trailing_offset_type", true),
    JsonFieldSpec::timestamp("expire_time", true),
    JsonFieldSpec::utf8("display_qty", true),
    JsonFieldSpec::utf8("emulation_trigger", true),
    JsonFieldSpec::utf8("trigger_instrument_id", true),
    JsonFieldSpec::utf8("contingency_type", true),
    JsonFieldSpec::utf8("order_list_id", true),
    JsonFieldSpec::utf8_json("linked_order_ids", true),
    JsonFieldSpec::utf8("parent_order_id", true),
    JsonFieldSpec::utf8("exec_algorithm_id", true),
    JsonFieldSpec::utf8_json("exec_algorithm_params", true),
    JsonFieldSpec::utf8("exec_spawn_id", true),
    JsonFieldSpec::utf8_json("tags", true),
    // Appended (not inserted) so older batches without `activation_price` fail with a clean
    // `MissingColumn` error rather than silently reading a shifted column.
    JsonFieldSpec::utf8("activation_price", true),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_DENIED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("reason", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_COMMAND_DENIED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("reason", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::utf8("venue_order_id", true),
    JsonFieldSpec::utf8("account_id", true),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_EMULATED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_SUBMITTED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("account_id", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_ACCEPTED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("venue_order_id", false),
    JsonFieldSpec::utf8("account_id", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_REJECTED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("account_id", false),
    JsonFieldSpec::utf8("reason", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::boolean("due_post_only", false),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_PENDING_CANCEL_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("account_id", true),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::utf8("venue_order_id", true),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_CANCELED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::utf8("venue_order_id", true),
    JsonFieldSpec::utf8("account_id", true),
    JsonFieldSpec::utf8("causation_id", true),
    JsonFieldSpec::utf8("reason", true),
];

const ORDER_CANCEL_REJECTED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("reason", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::utf8("venue_order_id", true),
    JsonFieldSpec::utf8("account_id", true),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_EXPIRED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::utf8("venue_order_id", true),
    JsonFieldSpec::utf8("account_id", true),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_TRIGGERED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::utf8("venue_order_id", true),
    JsonFieldSpec::utf8("account_id", true),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_PENDING_UPDATE_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("account_id", true),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::utf8("venue_order_id", true),
    JsonFieldSpec::utf8("causation_id", true),
    JsonFieldSpec::utf8("quantity", true),
];

const ORDER_RELEASED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("released_price", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_MODIFY_REJECTED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("reason", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::utf8("venue_order_id", true),
    JsonFieldSpec::utf8("account_id", true),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_UPDATED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("venue_order_id", true),
    JsonFieldSpec::utf8("account_id", true),
    JsonFieldSpec::utf8("quantity", false),
    JsonFieldSpec::utf8("price", true),
    JsonFieldSpec::utf8("trigger_price", true),
    JsonFieldSpec::utf8("protection_price", true),
    JsonFieldSpec::boolean("is_quote_quantity", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_FILLED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("venue_order_id", false),
    JsonFieldSpec::utf8("account_id", false),
    JsonFieldSpec::utf8("trade_id", false),
    JsonFieldSpec::utf8("order_side", false),
    JsonFieldSpec::utf8("order_type", false),
    JsonFieldSpec::utf8("last_qty", false),
    JsonFieldSpec::utf8("last_px", false),
    JsonFieldSpec::utf8("currency", false),
    JsonFieldSpec::utf8("liquidity_side", false),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::utf8("position_id", true),
    JsonFieldSpec::utf8("commission", true),
    JsonFieldSpec::utf8_json("info", true),
    JsonFieldSpec::utf8("causation_id", true),
];

const ORDER_FILL_VOIDED_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("venue_order_id", false),
    JsonFieldSpec::utf8("account_id", false),
    JsonFieldSpec::utf8("correction_id", false),
    JsonFieldSpec::utf8("trade_id", false),
    JsonFieldSpec::utf8("voided_qty", false),
    JsonFieldSpec::utf8("commission_voided", true),
    JsonFieldSpec::utf8("order_side", false),
    JsonFieldSpec::utf8("order_type", false),
    JsonFieldSpec::utf8("last_px", false),
    JsonFieldSpec::utf8("currency", false),
    JsonFieldSpec::utf8("liquidity_side", false),
    JsonFieldSpec::utf8("position_id", true),
    JsonFieldSpec::utf8("reason", true),
    JsonFieldSpec::utf8_json("info", true),
    JsonFieldSpec::utf8("event_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::boolean("reconciliation", false),
    JsonFieldSpec::boolean("is_reopened", false),
    JsonFieldSpec::utf8("causation_id", true),
];

macro_rules! impl_order_event_arrow {
    ($type:ty, $type_name:expr, $fields:expr) => {
        impl ArrowSchemaProvider for $type {
            fn get_schema(metadata: Option<HashMap<String, String>>) -> Schema {
                schema_for_type($type_name, metadata, $fields)
            }
        }

        impl EncodeToRecordBatch for $type {
            fn encode_batch<T>(
                metadata: &HashMap<String, String>,
                data: &[T],
            ) -> Result<RecordBatch, ArrowError>
            where
                T: std::borrow::Borrow<Self>,
            {
                encode_batch(
                    $type_name,
                    metadata,
                    data.iter().map(std::borrow::Borrow::borrow),
                    $fields,
                )
            }

            fn metadata(&self) -> HashMap<String, String> {
                instrument_metadata($type_name, self.instrument_id)
            }
        }

        impl DecodeTypedFromRecordBatch for $type {
            fn decode_typed_batch(
                metadata: &HashMap<String, String>,
                record_batch: RecordBatch,
            ) -> Result<Vec<Self>, EncodingError> {
                let is_missing_optional = |field: &JsonFieldSpec| {
                    matches!(
                        (field.name, $type_name),
                        ("causation_id" | "quantity", _) | ("reason", "OrderCanceled")
                    ) && field.nullable
                        && record_batch.column_by_name(field.name).is_none()
                };
                if $fields.iter().any(is_missing_optional) {
                    let fields: Vec<_> = $fields
                        .iter()
                        .copied()
                        .filter(|field| !is_missing_optional(field))
                        .collect();
                    return decode_batch(metadata, &record_batch, &fields, Some($type_name));
                }
                decode_batch(metadata, &record_batch, $fields, Some($type_name))
            }
        }
    };
}

impl_order_event_arrow!(
    OrderInitialized,
    "OrderInitialized",
    ORDER_INITIALIZED_FIELDS
);
impl_order_event_arrow!(OrderDenied, "OrderDenied", ORDER_DENIED_FIELDS);
impl_order_event_arrow!(
    OrderModifyDenied,
    "OrderModifyDenied",
    ORDER_COMMAND_DENIED_FIELDS
);
impl_order_event_arrow!(
    OrderCancelDenied,
    "OrderCancelDenied",
    ORDER_COMMAND_DENIED_FIELDS
);
impl_order_event_arrow!(OrderEmulated, "OrderEmulated", ORDER_EMULATED_FIELDS);
impl_order_event_arrow!(OrderSubmitted, "OrderSubmitted", ORDER_SUBMITTED_FIELDS);
impl_order_event_arrow!(OrderAccepted, "OrderAccepted", ORDER_ACCEPTED_FIELDS);
impl_order_event_arrow!(OrderRejected, "OrderRejected", ORDER_REJECTED_FIELDS);
impl_order_event_arrow!(
    OrderPendingCancel,
    "OrderPendingCancel",
    ORDER_PENDING_CANCEL_FIELDS
);
impl_order_event_arrow!(OrderCanceled, "OrderCanceled", ORDER_CANCELED_FIELDS);
impl_order_event_arrow!(
    OrderCancelRejected,
    "OrderCancelRejected",
    ORDER_CANCEL_REJECTED_FIELDS
);
impl_order_event_arrow!(OrderExpired, "OrderExpired", ORDER_EXPIRED_FIELDS);
impl_order_event_arrow!(OrderTriggered, "OrderTriggered", ORDER_TRIGGERED_FIELDS);
impl_order_event_arrow!(
    OrderPendingUpdate,
    "OrderPendingUpdate",
    ORDER_PENDING_UPDATE_FIELDS
);
impl_order_event_arrow!(OrderReleased, "OrderReleased", ORDER_RELEASED_FIELDS);
impl_order_event_arrow!(
    OrderModifyRejected,
    "OrderModifyRejected",
    ORDER_MODIFY_REJECTED_FIELDS
);
impl_order_event_arrow!(OrderUpdated, "OrderUpdated", ORDER_UPDATED_FIELDS);
impl_order_event_arrow!(OrderFilled, "OrderFilled", ORDER_FILLED_FIELDS);
impl_order_event_arrow!(OrderFillVoided, "OrderFillVoided", ORDER_FILL_VOIDED_FIELDS);

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use indexmap::IndexMap;
    use nautilus_core::UUID4;
    use nautilus_model::{
        events::order::{
            spec::OrderFillVoidedSpec,
            stubs::{
                order_accepted, order_cancel_rejected, order_denied_max_submitted_rate,
                order_emulated, order_expired, order_filled, order_initialized_buy_limit,
                order_modify_rejected, order_pending_cancel, order_pending_update,
                order_rejected_insufficient_margin, order_released, order_submitted,
                order_triggered, order_updated,
            },
        },
        identifiers::PositionId,
        types::{Money, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use ustr::Ustr;

    use super::*;

    #[rstest]
    fn test_order_initialized_round_trip(order_initialized_buy_limit: OrderInitialized) {
        let event = OrderInitialized {
            limit_offset: Some(Decimal::from_str("0.123456789123456789").unwrap()),
            trailing_offset: Some(Decimal::from_str("0.987654321987654321").unwrap()),
            causation_id: Some(UUID4::new()),
            ..order_initialized_buy_limit
        };
        let metadata = event.metadata();
        let batch =
            OrderInitialized::encode_batch(&metadata, std::slice::from_ref(&event)).unwrap();
        let decoded =
            OrderInitialized::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(decoded, vec![event]);
    }

    #[rstest]
    fn test_order_filled_round_trip(order_filled: OrderFilled) {
        let event = OrderFilled {
            causation_id: Some(UUID4::new()),
            ..order_filled
        };

        let metadata = event.metadata();
        let batch = OrderFilled::encode_batch(&metadata, std::slice::from_ref(&event)).unwrap();
        let decoded =
            OrderFilled::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(decoded, vec![event]);
    }

    #[rstest]
    fn test_order_filled_exact_usd_round_trip(mut order_filled: OrderFilled) {
        order_filled.commission = Some(Money::from_str_exact("0.000001 USD").unwrap());
        let metadata = order_filled.metadata();
        let batch =
            OrderFilled::encode_batch(&metadata, std::slice::from_ref(&order_filled)).unwrap();
        let decoded =
            OrderFilled::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(decoded, vec![order_filled]);
    }

    #[rstest]
    fn test_order_fill_voided_round_trip() {
        roundtrip(OrderFillVoidedSpec::builder().is_reopened(true).build());
    }

    #[rstest]
    fn test_order_fill_voided_populated_optionals_round_trip() {
        let mut event = OrderFillVoidedSpec::builder()
            .voided_qty(Quantity::from("0.561000"))
            .commission_voided(Money::from("12.20000000 USDT"))
            .position_id(PositionId::from("P-001"))
            .reason(Ustr::from("VENUE_VOID"))
            .info(IndexMap::from([(Ustr::from("source"), Ustr::from("test"))]))
            .is_reopened(true)
            .build();
        event.causation_id = Some(UUID4::new());

        roundtrip(event);
    }

    #[rstest]
    fn test_order_fill_voided_rejects_missing_reason_column() {
        let event = OrderFillVoidedSpec::builder().build();
        let batch = OrderFillVoided::encode_batch(&event.metadata(), &[event]).unwrap();
        let columns: Vec<_> = (0..batch.num_columns())
            .filter(|&index| batch.schema().field(index).name() != "reason")
            .collect();
        let batch = batch.project(&columns).unwrap();

        let error = OrderFillVoided::decode_typed_batch(&batch.schema().metadata().into(), batch)
            .unwrap_err();

        assert!(matches!(error, EncodingError::MissingColumn("reason", 16)));
    }

    fn roundtrip<T>(event: T)
    where
        T: ArrowSchemaProvider
            + EncodeToRecordBatch
            + DecodeTypedFromRecordBatch
            + Clone
            + PartialEq
            + std::fmt::Debug,
    {
        let metadata = event.metadata();
        let batch = T::encode_batch(&metadata, std::slice::from_ref(&event)).unwrap();
        let decoded = T::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();
        assert_eq!(decoded, vec![event]);
    }

    #[rstest]
    #[case::updated(0)]
    #[case::pending_update(1)]
    #[case::pending_cancel(2)]
    #[case::modify_rejected(3)]
    #[case::cancel_rejected(4)]
    fn test_legacy_command_event_without_causation_column(
        #[case] kind: usize,
        order_updated: OrderUpdated,
        order_pending_update: OrderPendingUpdate,
        order_pending_cancel: OrderPendingCancel,
        order_modify_rejected: OrderModifyRejected,
        order_cancel_rejected: OrderCancelRejected,
    ) {
        match kind {
            0 => roundtrip_without_causation(order_updated),
            1 => roundtrip_without_causation(order_pending_update),
            2 => roundtrip_without_causation(order_pending_cancel),
            3 => roundtrip_without_causation(order_modify_rejected),
            4 => roundtrip_without_causation(order_cancel_rejected),
            _ => unreachable!(),
        }
    }

    #[rstest]
    #[case::initialized(order_initialized_buy_limit::default())]
    #[case::denied(order_denied_max_submitted_rate::default())]
    #[case::emulated(order_emulated::default())]
    #[case::submitted(order_submitted::default())]
    #[case::accepted(order_accepted::default())]
    #[case::rejected(order_rejected_insufficient_margin::default())]
    #[case::expired(order_expired::default())]
    #[case::triggered(order_triggered::default())]
    #[case::released(order_released::default())]
    #[case::filled(order_filled::default())]
    fn test_legacy_event_without_causation_column<T>(#[case] event: T)
    where
        T: ArrowSchemaProvider
            + EncodeToRecordBatch
            + DecodeTypedFromRecordBatch
            + Clone
            + PartialEq
            + std::fmt::Debug,
    {
        roundtrip_without_causation(event);
    }

    fn roundtrip_without_causation<T>(event: T)
    where
        T: ArrowSchemaProvider
            + EncodeToRecordBatch
            + DecodeTypedFromRecordBatch
            + Clone
            + PartialEq
            + std::fmt::Debug,
    {
        let metadata = event.metadata();
        let batch = T::encode_batch(&metadata, std::slice::from_ref(&event)).unwrap();
        let columns: Vec<_> = batch
            .schema()
            .fields()
            .iter()
            .enumerate()
            .filter_map(|(index, field)| (field.name() != "causation_id").then_some(index))
            .collect();
        let batch = batch.project(&columns).unwrap();
        let decoded = T::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();
        assert_eq!(decoded, vec![event]);
    }

    #[rstest]
    fn test_order_denied_round_trip(mut order_denied_max_submitted_rate: OrderDenied) {
        order_denied_max_submitted_rate.causation_id = Some(UUID4::new());
        roundtrip(order_denied_max_submitted_rate);
    }

    #[rstest]
    #[case(true)]
    #[case(false)]
    fn test_order_command_denied_round_trip(#[case] known_order: bool) {
        use nautilus_model::{
            events::order::spec::{OrderCancelDeniedSpec, OrderModifyDeniedSpec},
            identifiers::{AccountId, VenueOrderId},
        };
        let cause = UUID4::new();
        let venue = known_order.then(|| VenueOrderId::new("VENUE-21"));
        let account = known_order.then(|| AccountId::new("ACCOUNT-45"));
        roundtrip(
            OrderModifyDeniedSpec::builder()
                .reason("modify refused".into())
                .causation_id(cause)
                .maybe_venue_order_id(venue)
                .maybe_account_id(account)
                .ts_event(17.into())
                .ts_init(29.into())
                .build(),
        );
        roundtrip(
            OrderCancelDeniedSpec::builder()
                .reason("cancel refused".into())
                .causation_id(cause)
                .maybe_venue_order_id(venue)
                .maybe_account_id(account)
                .ts_event(31.into())
                .ts_init(47.into())
                .build(),
        );
    }

    #[rstest]
    fn test_order_submitted_round_trip(mut order_submitted: OrderSubmitted) {
        order_submitted.causation_id = Some(UUID4::new());
        roundtrip(order_submitted);
    }

    #[rstest]
    fn test_order_accepted_round_trip(mut order_accepted: OrderAccepted) {
        order_accepted.causation_id = Some(UUID4::new());
        roundtrip(order_accepted);
    }

    #[rstest]
    fn test_order_rejected_round_trip(mut order_rejected_insufficient_margin: OrderRejected) {
        order_rejected_insufficient_margin.causation_id = Some(UUID4::new());
        roundtrip(order_rejected_insufficient_margin);
    }

    #[rstest]
    fn test_order_canceled_round_trip() {
        roundtrip(OrderCanceled {
            causation_id: Some(UUID4::new()),
            reason: Some(Ustr::from("VENUE_CANCEL")),
            ..OrderCanceled::default()
        });
    }

    #[rstest]
    fn test_order_canceled_legacy_decode_without_optional_columns() {
        let event = OrderCanceled::default();
        let metadata = event.metadata();
        let batch = encode_batch(
            "OrderCanceled",
            &metadata,
            [&event],
            &ORDER_CANCELED_FIELDS[..ORDER_CANCELED_FIELDS.len() - 2],
        )
        .unwrap();
        let decoded =
            OrderCanceled::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(decoded, vec![event]);
    }

    #[rstest]
    fn test_order_updated_round_trip(mut order_updated: OrderUpdated) {
        order_updated.causation_id = Some(UUID4::new());
        roundtrip(order_updated);
    }

    #[rstest]
    fn test_order_triggered_round_trip(mut order_triggered: OrderTriggered) {
        order_triggered.causation_id = Some(UUID4::new());
        roundtrip(order_triggered);
    }

    #[rstest]
    fn test_order_expired_round_trip(mut order_expired: OrderExpired) {
        order_expired.causation_id = Some(UUID4::new());
        roundtrip(order_expired);
    }

    #[rstest]
    fn test_order_pending_update_round_trip(mut order_pending_update: OrderPendingUpdate) {
        order_pending_update.causation_id = Some(UUID4::new());
        order_pending_update.quantity = Some(Quantity::from("15.5"));
        roundtrip(order_pending_update);
    }

    #[rstest]
    fn test_order_pending_update_legacy_decode_without_optional_columns(
        order_pending_update: OrderPendingUpdate,
        #[values(false, true)] include_causation: bool,
    ) {
        let mut expected = order_pending_update;
        expected.causation_id = include_causation.then(UUID4::new);
        expected.quantity = None;

        let legacy_fields: Vec<_> = ORDER_PENDING_UPDATE_FIELDS
            .iter()
            .copied()
            .filter(|field| {
                field.name != "quantity" && (include_causation || field.name != "causation_id")
            })
            .collect();

        let metadata = expected.metadata();
        let batch = encode_batch(
            "OrderPendingUpdate",
            &metadata,
            std::iter::once(&expected),
            &legacy_fields,
        )
        .unwrap();
        let decoded =
            OrderPendingUpdate::decode_typed_batch(&batch.schema().metadata().into(), batch)
                .unwrap();

        assert_eq!(decoded, vec![expected]);
    }

    #[rstest]
    fn test_order_pending_update_none_account_round_trip(order_pending_update: OrderPendingUpdate) {
        roundtrip(OrderPendingUpdate {
            account_id: None,
            ..order_pending_update
        });
    }

    #[rstest]
    fn test_order_pending_cancel_round_trip(mut order_pending_cancel: OrderPendingCancel) {
        order_pending_cancel.causation_id = Some(UUID4::new());
        roundtrip(order_pending_cancel);
    }

    #[rstest]
    fn test_order_pending_cancel_none_account_round_trip(order_pending_cancel: OrderPendingCancel) {
        roundtrip(OrderPendingCancel {
            account_id: None,
            ..order_pending_cancel
        });
    }

    #[rstest]
    fn test_order_cancel_rejected_round_trip(mut order_cancel_rejected: OrderCancelRejected) {
        order_cancel_rejected.causation_id = Some(UUID4::new());
        roundtrip(order_cancel_rejected);
    }

    #[rstest]
    fn test_order_modify_rejected_round_trip(mut order_modify_rejected: OrderModifyRejected) {
        order_modify_rejected.causation_id = Some(UUID4::new());
        roundtrip(order_modify_rejected);
    }

    #[rstest]
    fn test_order_emulated_round_trip(mut order_emulated: OrderEmulated) {
        order_emulated.causation_id = Some(UUID4::new());
        roundtrip(order_emulated);
    }

    #[rstest]
    fn test_order_released_round_trip(mut order_released: OrderReleased) {
        order_released.causation_id = Some(UUID4::new());
        roundtrip(order_released);
    }
}
