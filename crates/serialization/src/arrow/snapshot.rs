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

use std::collections::HashMap;

use arrow::{datatypes::Schema, error::ArrowError, record_batch::RecordBatch};
use nautilus_model::events::{OrderSnapshot, PositionSnapshot};

use super::{
    ArrowSchemaProvider, DecodeTypedFromRecordBatch, EncodeToRecordBatch, EncodingError,
    json::{JsonFieldSpec, decode_batch, encode_batch, instrument_metadata, schema_for_type},
};

const ORDER_SNAPSHOT_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", false),
    JsonFieldSpec::utf8("venue_order_id", true),
    JsonFieldSpec::utf8("position_id", true),
    JsonFieldSpec::utf8("account_id", true),
    JsonFieldSpec::utf8("last_trade_id", true),
    JsonFieldSpec::utf8("order_type", false),
    JsonFieldSpec::utf8("order_side", false),
    JsonFieldSpec::utf8("quantity", false),
    JsonFieldSpec::utf8("price", true),
    JsonFieldSpec::utf8("trigger_price", true),
    JsonFieldSpec::utf8("trigger_type", true),
    JsonFieldSpec::utf8("limit_offset", true),
    JsonFieldSpec::utf8("trailing_offset", true),
    JsonFieldSpec::utf8("trailing_offset_type", true),
    JsonFieldSpec::utf8("time_in_force", false),
    JsonFieldSpec::timestamp("expire_time", true),
    JsonFieldSpec::utf8("filled_qty", false),
    JsonFieldSpec::utf8("liquidity_side", true),
    JsonFieldSpec::utf8("avg_px", true),
    JsonFieldSpec::utf8("slippage", true),
    JsonFieldSpec::utf8_json("commissions", false),
    JsonFieldSpec::utf8("status", false),
    JsonFieldSpec::boolean("is_post_only", false),
    JsonFieldSpec::boolean("is_reduce_only", false),
    JsonFieldSpec::boolean("is_quote_quantity", false),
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
    JsonFieldSpec::utf8("init_id", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::timestamp("ts_last", false),
    // Appended (not inserted) so older batches without `activation_price` fail with a clean
    // `MissingColumn` error rather than silently reading a shifted column.
    JsonFieldSpec::utf8("activation_price", true),
    JsonFieldSpec::utf8("causation_id", true),
];

const POSITION_SNAPSHOT_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("trader_id", false),
    JsonFieldSpec::utf8("strategy_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("position_id", false),
    JsonFieldSpec::utf8("account_id", false),
    JsonFieldSpec::utf8("opening_order_id", false),
    JsonFieldSpec::utf8("closing_order_id", true),
    JsonFieldSpec::utf8("entry", false),
    JsonFieldSpec::utf8("side", false),
    JsonFieldSpec::utf8("signed_qty", false),
    JsonFieldSpec::utf8("quantity", false),
    JsonFieldSpec::utf8("peak_qty", false),
    JsonFieldSpec::utf8("quote_currency", false),
    JsonFieldSpec::utf8("base_currency", true),
    JsonFieldSpec::utf8("settlement_currency", false),
    JsonFieldSpec::utf8("avg_px_open", false),
    JsonFieldSpec::utf8("avg_px_close", true),
    JsonFieldSpec::f64("realized_return", true),
    JsonFieldSpec::utf8("realized_pnl", true),
    JsonFieldSpec::utf8("unrealized_pnl", true),
    JsonFieldSpec::utf8_json("commissions", false),
    JsonFieldSpec::u64("duration_ns", true),
    JsonFieldSpec::timestamp("ts_opened", false),
    JsonFieldSpec::timestamp("ts_closed", true),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::timestamp("ts_last", false),
    JsonFieldSpec::utf8_json("replay_state", true),
];

macro_rules! impl_snapshot_arrow {
    ($type:ty, $type_name:expr, $fields:expr) => {
        impl_snapshot_arrow!($type, $type_name, $fields, |_: &RecordBatch| $fields);
    };
    ($type:ty, $type_name:expr, $fields:expr, $decode_fields:expr) => {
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
                let fields = ($decode_fields)(&record_batch);
                decode_batch(metadata, &record_batch, fields, Some($type_name))
            }
        }
    };
}

impl_snapshot_arrow!(
    OrderSnapshot,
    "OrderSnapshot",
    ORDER_SNAPSHOT_FIELDS,
    order_snapshot_decode_fields
);
impl_snapshot_arrow!(
    PositionSnapshot,
    "PositionSnapshot",
    POSITION_SNAPSHOT_FIELDS
);

// Older files omit the causation ID
fn order_snapshot_decode_fields(record_batch: &RecordBatch) -> &'static [JsonFieldSpec] {
    if record_batch.schema().index_of("causation_id").is_ok() {
        ORDER_SNAPSHOT_FIELDS
    } else {
        &ORDER_SNAPSHOT_FIELDS[..ORDER_SNAPSHOT_FIELDS.len() - 1]
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use arrow::datatypes::DataType;
    use nautilus_core::{DurationNanos, UUID4, UnixNanos};
    use nautilus_model::{
        enums::{OrderSide, OrderType, PositionSide, TrailingOffsetType},
        identifiers::{AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TraderId},
        orders::OrderTestBuilder,
        types::{Currency, Money, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use super::*;

    #[rstest]
    fn test_order_snapshot_round_trip_preserves_decimal_precision() {
        let order = OrderTestBuilder::new(OrderType::TrailingStopLimit)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .side(OrderSide::Buy)
            .price(Price::from("50000"))
            .trigger_price(Price::from("50500"))
            .limit_offset(Decimal::from_str("0.123456789123456789").unwrap())
            .trailing_offset(Decimal::from_str("0.987654321987654321").unwrap())
            .trailing_offset_type(TrailingOffsetType::Price)
            .quantity(Quantity::from("0.5"))
            .build();
        let snapshot = OrderSnapshot::from(order);
        let metadata = snapshot.metadata();
        let batch =
            OrderSnapshot::encode_batch(&metadata, std::slice::from_ref(&snapshot)).unwrap();
        let decoded =
            OrderSnapshot::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(decoded, vec![snapshot]);
    }

    #[rstest]
    fn test_order_snapshot_round_trip_preserves_causation_id() {
        let mut snapshot = make_order_snapshot(None, None);
        snapshot.causation_id = Some(UUID4::new());
        let metadata = snapshot.metadata();
        let batch =
            OrderSnapshot::encode_batch(&metadata, std::slice::from_ref(&snapshot)).unwrap();
        let decoded =
            OrderSnapshot::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(decoded, vec![snapshot]);
    }

    #[rstest]
    fn test_order_snapshot_legacy_decode_without_causation_column() {
        let snapshot = make_order_snapshot(None, None);
        let metadata = snapshot.metadata();
        let batch = encode_batch(
            "OrderSnapshot",
            &metadata,
            [&snapshot],
            &ORDER_SNAPSHOT_FIELDS[..ORDER_SNAPSHOT_FIELDS.len() - 1],
        )
        .unwrap();
        let decoded =
            OrderSnapshot::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(decoded, vec![snapshot]);
    }

    fn make_order_snapshot(avg_px: Option<Decimal>, slippage: Option<Decimal>) -> OrderSnapshot {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .side(OrderSide::Buy)
            .price(Price::from("50000"))
            .quantity(Quantity::from("0.5"))
            .build();
        let mut snapshot = OrderSnapshot::from(order);
        snapshot.avg_px = avg_px;
        snapshot.slippage = slippage;
        snapshot
    }

    // The catalog spec before `avg_px` and `slippage` became exact
    fn float64_fields() -> Vec<JsonFieldSpec> {
        ORDER_SNAPSHOT_FIELDS
            .iter()
            .map(|spec| match spec.name {
                "avg_px" | "slippage" => JsonFieldSpec::f64(spec.name, spec.nullable),
                _ => *spec,
            })
            .collect()
    }

    #[rstest]
    fn test_order_snapshot_round_trip_preserves_exact_avg_px_and_slippage() {
        // A quotient at full `Decimal` scale, which is the precision the `Float64` column could
        // not hold.
        let snapshot = make_order_snapshot(
            Some(Decimal::from_str("1.6666666666666666666666666667").unwrap()),
            Some(Decimal::from_str("0.0000000000000000000000000001").unwrap()),
        );
        let metadata = snapshot.metadata();
        let batch =
            OrderSnapshot::encode_batch(&metadata, std::slice::from_ref(&snapshot)).unwrap();

        let avg_px_field = batch.schema().field_with_name("avg_px").unwrap().clone();
        let slippage_field = batch.schema().field_with_name("slippage").unwrap().clone();
        let decoded =
            OrderSnapshot::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(avg_px_field.data_type(), &DataType::Utf8);
        assert_eq!(slippage_field.data_type(), &DataType::Utf8);
        assert_eq!(decoded, vec![snapshot]);
    }

    #[rstest]
    fn test_order_snapshot_round_trip_null_avg_px_and_slippage() {
        let snapshot = make_order_snapshot(None, None);
        let metadata = snapshot.metadata();
        let batch =
            OrderSnapshot::encode_batch(&metadata, std::slice::from_ref(&snapshot)).unwrap();
        let decoded =
            OrderSnapshot::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(decoded, vec![snapshot]);
    }

    #[rstest]
    fn test_order_snapshot_rejects_float64_avg_px_column() {
        // Converting a float into an exact price would lose precision silently
        let snapshot = make_order_snapshot(Some(dec!(1.07)), Some(dec!(0.07)));
        let metadata = snapshot.metadata();
        let batch = encode_batch(
            "OrderSnapshot",
            &metadata,
            std::slice::from_ref(&snapshot),
            &float64_fields(),
        )
        .unwrap();

        let error = OrderSnapshot::decode_typed_batch(&batch.schema().metadata().into(), batch)
            .unwrap_err();

        assert!(matches!(
            error,
            EncodingError::InvalidColumnType("avg_px", _, DataType::Utf8, DataType::Float64)
        ));
    }

    fn make_position_snapshot() -> PositionSnapshot {
        PositionSnapshot {
            trader_id: TraderId::from("TRADER-001"),
            strategy_id: StrategyId::from("EMA-CROSS"),
            instrument_id: InstrumentId::from("EURUSD.SIM"),
            position_id: PositionId::from("P-001"),
            account_id: AccountId::from("SIM-001"),
            opening_order_id: ClientOrderId::from("O-1"),
            closing_order_id: Some(ClientOrderId::from("O-2")),
            entry: OrderSide::Buy,
            side: PositionSide::Long,
            signed_qty: dec!(100.0),
            quantity: Quantity::from("100"),
            peak_qty: Quantity::from("100"),
            quote_currency: Currency::USD(),
            base_currency: Some(Currency::EUR()),
            settlement_currency: Currency::USD(),
            avg_px_open: dec!(1.0500123456789012345678901234),
            avg_px_close: Some(dec!(1.0600123456789012345678901234)),
            realized_return: Some(0.0095),
            realized_pnl: Some(Money::new(100.0, Currency::USD())),
            unrealized_pnl: Some(Money::new(50.0, Currency::USD())),
            commissions: vec![Money::new(2.0, Currency::USD())],
            duration_ns: Some(DurationNanos::new(3_600_000_000_000)),
            ts_opened: UnixNanos::from(1_000_000_000),
            ts_closed: Some(UnixNanos::from(4_600_000_000)),
            ts_init: UnixNanos::from(2_000_000_000),
            ts_last: UnixNanos::from(4_600_000_000),
            replay_state: None,
        }
    }

    #[rstest]
    fn test_position_snapshot_round_trip() {
        let mut snapshot = make_position_snapshot();
        snapshot.replay_state = Some(serde_json::json!({"fill_voids": []}));
        let metadata = snapshot.metadata();
        let batch =
            PositionSnapshot::encode_batch(&metadata, std::slice::from_ref(&snapshot)).unwrap();
        let decoded =
            PositionSnapshot::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(decoded, vec![snapshot]);
    }

    #[rstest]
    fn test_position_snapshot_round_trip_null_optionals() {
        let mut snapshot = make_position_snapshot();
        snapshot.closing_order_id = None;
        snapshot.base_currency = None;
        snapshot.avg_px_close = None;
        snapshot.realized_return = None;
        snapshot.realized_pnl = None;
        snapshot.unrealized_pnl = None;
        snapshot.duration_ns = None;
        snapshot.ts_closed = None;

        let metadata = snapshot.metadata();
        let batch =
            PositionSnapshot::encode_batch(&metadata, std::slice::from_ref(&snapshot)).unwrap();
        let decoded =
            PositionSnapshot::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(decoded, vec![snapshot]);
    }
}
