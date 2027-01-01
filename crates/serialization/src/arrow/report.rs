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

use std::{borrow::Borrow, collections::HashMap, sync::Arc};

use arrow::{array::BooleanArray, datatypes::Schema, error::ArrowError, record_batch::RecordBatch};
use nautilus_model::reports::{
    ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport,
};

use super::{
    ArrowSchemaProvider, DecodeTypedFromRecordBatch, EncodeToRecordBatch, EncodingError,
    json::{
        JsonFieldSpec, decode_batch, encode_batch, instrument_metadata, metadata_for_type,
        schema_for_type,
    },
};

const ORDER_STATUS_REPORT_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("account_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("client_order_id", true),
    JsonFieldSpec::utf8("venue_order_id", false),
    JsonFieldSpec::utf8("order_side", false),
    JsonFieldSpec::utf8("order_type", false),
    JsonFieldSpec::utf8("time_in_force", false),
    JsonFieldSpec::utf8("order_status", false),
    JsonFieldSpec::utf8("quantity", false),
    JsonFieldSpec::utf8("filled_qty", false),
    JsonFieldSpec::utf8("report_id", false),
    JsonFieldSpec::timestamp("ts_accepted", false),
    JsonFieldSpec::timestamp("ts_last", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::utf8("order_list_id", true),
    JsonFieldSpec::utf8("venue_position_id", true),
    JsonFieldSpec::utf8_json("linked_order_ids", true),
    JsonFieldSpec::utf8("parent_order_id", true),
    JsonFieldSpec::utf8("contingency_type", false),
    JsonFieldSpec::timestamp("expire_time", true),
    JsonFieldSpec::utf8("price", true),
    JsonFieldSpec::utf8("activation_price", true),
    JsonFieldSpec::utf8("trigger_price", true),
    JsonFieldSpec::utf8("trigger_type", true),
    JsonFieldSpec::utf8("limit_offset", true),
    JsonFieldSpec::utf8("trailing_offset", true),
    JsonFieldSpec::utf8("trailing_offset_type", false),
    JsonFieldSpec::utf8("avg_px", true),
    JsonFieldSpec::utf8("display_qty", true),
    JsonFieldSpec::boolean("post_only", false),
    JsonFieldSpec::boolean("reduce_only", false),
    JsonFieldSpec::utf8("cancel_reason", true),
    JsonFieldSpec::timestamp("ts_triggered", true),
];

const FILL_REPORT_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("account_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("venue_order_id", false),
    JsonFieldSpec::utf8("trade_id", false),
    JsonFieldSpec::utf8("order_side", false),
    JsonFieldSpec::utf8("last_qty", false),
    JsonFieldSpec::utf8("last_px", false),
    JsonFieldSpec::utf8("commission", false),
    JsonFieldSpec::utf8("liquidity_side", false),
    JsonFieldSpec::utf8("report_id", false),
    JsonFieldSpec::timestamp("ts_event", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::utf8("client_order_id", true),
    JsonFieldSpec::utf8("venue_position_id", true),
    JsonFieldSpec::utf8("avg_px", true),
    JsonFieldSpec::boolean("is_settlement", true),
];

const POSITION_STATUS_REPORT_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("account_id", false),
    JsonFieldSpec::utf8("instrument_id", false),
    JsonFieldSpec::utf8("position_side", false),
    JsonFieldSpec::utf8("quantity", false),
    JsonFieldSpec::utf8("signed_decimal_qty", false),
    JsonFieldSpec::utf8("report_id", false),
    JsonFieldSpec::timestamp("ts_last", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::utf8("venue_position_id", true),
    JsonFieldSpec::utf8("avg_px_open", true),
    JsonFieldSpec::utf8("avg_px_open_reconciliation", true),
    JsonFieldSpec::u64("avg_px_open_precision", true),
    JsonFieldSpec::utf8("liquidation_price", true),
];

const EXECUTION_MASS_STATUS_FIELDS: &[JsonFieldSpec] = &[
    JsonFieldSpec::utf8("client_id", false),
    JsonFieldSpec::utf8("account_id", false),
    JsonFieldSpec::utf8("venue", false),
    JsonFieldSpec::utf8("report_id", false),
    JsonFieldSpec::timestamp("ts_init", false),
    JsonFieldSpec::utf8_json("order_reports", false),
    JsonFieldSpec::utf8_json("fill_reports", false),
    JsonFieldSpec::utf8_json("position_reports", false),
    JsonFieldSpec::timestamp("lookback_start", true),
    JsonFieldSpec::boolean("reports_complete", true),
    JsonFieldSpec::utf8_json("option_deliveries", true),
    JsonFieldSpec::utf8_json("position_settlements", true),
];

macro_rules! impl_report_arrow {
    ($type:ty, $type_name:expr, $fields:expr) => {
        impl_report_arrow!($type, $type_name, $fields, |_: &RecordBatch| $fields);
    };
    ($type:ty, $type_name:expr, $fields:expr, $decode_fields:expr) => {
        impl_report_arrow!($type, $type_name, $fields, $decode_fields, |batch, _| Ok(
            batch
        ));
    };
    ($type:ty, $type_name:expr, $fields:expr, $decode_fields:expr, $complete_batch:expr) => {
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
                let batch = encode_batch(
                    $type_name,
                    metadata,
                    data.iter().map(std::borrow::Borrow::borrow),
                    $fields,
                )?;
                ($complete_batch)(batch, data)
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

impl_report_arrow!(
    OrderStatusReport,
    "OrderStatusReport",
    ORDER_STATUS_REPORT_FIELDS
);
impl_report_arrow!(
    FillReport,
    "FillReport",
    FILL_REPORT_FIELDS,
    fill_report_decode_fields,
    with_settlement_flags
);
impl_report_arrow!(
    PositionStatusReport,
    "PositionStatusReport",
    POSITION_STATUS_REPORT_FIELDS,
    position_status_report_decode_fields
);

// Serde omits a false settlement flag, which would leave a null that SQL filters skip
fn with_settlement_flags<T: Borrow<FillReport>>(
    batch: RecordBatch,
    reports: &[T],
) -> Result<RecordBatch, ArrowError> {
    let (schema, mut columns, _) = batch.into_parts();
    let flags: Vec<_> = reports
        .iter()
        .map(|report| report.borrow().is_settlement)
        .collect();
    columns[schema.index_of("is_settlement")?] = Arc::new(BooleanArray::from(flags));
    RecordBatch::try_new(schema, columns)
}

// Older files omit average price and the settlement flag
fn fill_report_decode_fields(record_batch: &RecordBatch) -> &'static [JsonFieldSpec] {
    let schema = record_batch.schema();
    if schema.index_of("avg_px").is_err() && schema.index_of("is_settlement").is_err() {
        &FILL_REPORT_FIELDS[..FILL_REPORT_FIELDS.len() - 2]
    } else {
        FILL_REPORT_FIELDS
    }
}

// Older files omit liquidation price and, before that, average reconciliation metadata
fn position_status_report_decode_fields(record_batch: &RecordBatch) -> &'static [JsonFieldSpec] {
    let schema = record_batch.schema();

    if schema.index_of("liquidation_price").is_ok() {
        POSITION_STATUS_REPORT_FIELDS
    } else if schema.index_of("avg_px_open_reconciliation").is_ok() {
        &POSITION_STATUS_REPORT_FIELDS[..POSITION_STATUS_REPORT_FIELDS.len() - 1]
    } else {
        &POSITION_STATUS_REPORT_FIELDS[..POSITION_STATUS_REPORT_FIELDS.len() - 3]
    }
}

impl ArrowSchemaProvider for ExecutionMassStatus {
    fn get_schema(metadata: Option<HashMap<String, String>>) -> Schema {
        schema_for_type(
            "ExecutionMassStatus",
            metadata,
            EXECUTION_MASS_STATUS_FIELDS,
        )
    }
}

impl EncodeToRecordBatch for ExecutionMassStatus {
    fn encode_batch<T>(
        metadata: &HashMap<String, String>,
        data: &[T],
    ) -> Result<RecordBatch, ArrowError>
    where
        T: std::borrow::Borrow<Self>,
    {
        encode_batch(
            "ExecutionMassStatus",
            metadata,
            data.iter().map(std::borrow::Borrow::borrow),
            EXECUTION_MASS_STATUS_FIELDS,
        )
    }

    fn metadata(&self) -> HashMap<String, String> {
        metadata_for_type("ExecutionMassStatus")
    }
}

impl DecodeTypedFromRecordBatch for ExecutionMassStatus {
    fn decode_typed_batch(
        metadata: &HashMap<String, String>,
        record_batch: RecordBatch,
    ) -> Result<Vec<Self>, EncodingError> {
        let fields = execution_mass_status_decode_fields(&record_batch);
        let mut reports: Vec<Self> =
            decode_batch(metadata, &record_batch, fields, Some("ExecutionMassStatus"))?;

        if fields.len() < EXECUTION_MASS_STATUS_FIELDS.len() {
            // Serde defaults a missing completeness flag to true, which the file does not support
            for report in &mut reports {
                report.set_report_window(None, false);
            }
        }

        Ok(reports)
    }
}

// Older files omit the report window, completeness, option deliveries, and position settlements
fn execution_mass_status_decode_fields(record_batch: &RecordBatch) -> &'static [JsonFieldSpec] {
    let schema = record_batch.schema();
    let (original, added) =
        EXECUTION_MASS_STATUS_FIELDS.split_at(EXECUTION_MASS_STATUS_FIELDS.len() - 4);

    if added
        .iter()
        .all(|field| schema.index_of(field.name).is_err())
    {
        original
    } else {
        EXECUTION_MASS_STATUS_FIELDS
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use arrow::array::AsArray;
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        data::InstrumentClose,
        enums::{
            AvgPxReconciliation, InstrumentCloseType, LiquiditySide, OrderSide, OrderStatus,
            OrderType, PositionSide, TimeInForce,
        },
        identifiers::{
            AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, TradeId, Venue,
            VenueOrderId,
        },
        reports::{OrderStatusReport, PositionStatusReport, mass_status::OptionDelivery},
        types::{Money, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::*;

    #[rstest]
    fn test_order_status_report_round_trip() {
        let report = OrderStatusReport::new(
            AccountId::from("SIM-001"),
            InstrumentId::from("AUDUSD.SIM"),
            Some(ClientOrderId::from("O-19700101-000000-001-001-1")),
            VenueOrderId::from("1"),
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            Quantity::from("100"),
            Quantity::from("25"),
            UnixNanos::from(1_000_000_000),
            UnixNanos::from(2_000_000_000),
            UnixNanos::from(3_000_000_000),
            None,
        )
        .with_linked_order_ids([ClientOrderId::from("O-19700101-000000-001-001-2")]);
        let report = OrderStatusReport {
            activation_price: Some(Price::from("1.05000")),
            limit_offset: Some(Decimal::from_str("0.123456789123456789").unwrap()),
            trailing_offset: Some(Decimal::from_str("0.987654321987654321").unwrap()),
            avg_px: Some(Decimal::from_str("1.23456789123456789").unwrap()),
            ..report
        };

        let metadata = report.metadata();
        let batch =
            OrderStatusReport::encode_batch(&metadata, std::slice::from_ref(&report)).unwrap();
        let decoded =
            OrderStatusReport::decode_typed_batch(&batch.schema().metadata().into(), batch)
                .unwrap();

        assert_eq!(decoded, vec![report]);
    }

    fn make_fill_report() -> FillReport {
        FillReport::new(
            AccountId::from("SIM-001"),
            InstrumentId::from("AUDUSD.SIM"),
            VenueOrderId::from("V-1"),
            TradeId::from("T-1"),
            OrderSide::Sell,
            Quantity::from("100"),
            Price::from("1.05000"),
            Money::from("1.25 USD"),
            LiquiditySide::Taker,
            Some(ClientOrderId::from("O-19700101-000000-001-001-1")),
            Some(PositionId::from("P-001")),
            UnixNanos::from(1_000_000_000),
            UnixNanos::from(2_000_000_000),
            None,
        )
    }

    #[rstest]
    #[case::ordinary(None, false)]
    #[case::settlement(Some(Decimal::from_str("1.23456789123456789").unwrap()), true)]
    fn test_fill_report_round_trip(#[case] avg_px: Option<Decimal>, #[case] is_settlement: bool) {
        let report = FillReport {
            avg_px,
            is_settlement,
            ..make_fill_report()
        };

        let metadata = report.metadata();
        let batch = FillReport::encode_batch(&metadata, std::slice::from_ref(&report)).unwrap();
        let settlement_flags = batch
            .column_by_name("is_settlement")
            .unwrap()
            .as_boolean()
            .clone();
        let decoded =
            FillReport::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(settlement_flags, BooleanArray::from(vec![is_settlement]));
        assert_eq!(decoded, vec![report]);
    }

    #[rstest]
    fn test_fill_report_legacy_decode_without_optional_columns() {
        let report = make_fill_report();
        let metadata = report.metadata();
        let batch = encode_batch(
            "FillReport",
            &metadata,
            [&report],
            &FILL_REPORT_FIELDS[..FILL_REPORT_FIELDS.len() - 2],
        )
        .unwrap();
        let decoded =
            FillReport::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap();

        assert_eq!(decoded, vec![report]);
    }

    #[rstest]
    #[case("avg_px")]
    #[case("is_settlement")]
    fn test_fill_report_decode_rejects_one_missing_optional_column(#[case] missing: &str) {
        let report = make_fill_report();
        let batch = FillReport::encode_batch(&report.metadata(), &[report]).unwrap();
        let columns: Vec<_> = (0..batch.num_columns())
            .filter(|&index| batch.schema().field(index).name() != missing)
            .collect();
        let batch = batch.project(&columns).unwrap();

        let error =
            FillReport::decode_typed_batch(&batch.schema().metadata().into(), batch).unwrap_err();

        assert!(matches!(error, EncodingError::MissingColumn(name, _) if name == missing));
    }

    #[rstest]
    #[case::reported(Some(Decimal::from_str("0.87654321987654321").unwrap()))]
    #[case::zero(Some(Decimal::ZERO))]
    #[case::unavailable(None)]
    fn test_position_status_report_round_trip_preserves_decimal_precision(
        #[case] liquidation_price: Option<Decimal>,
    ) {
        let report = PositionStatusReport {
            account_id: AccountId::from("SIM-001"),
            instrument_id: InstrumentId::from("AUDUSD.SIM"),
            position_side: PositionSide::Long,
            quantity: Quantity::from("100.25"),
            signed_decimal_qty: Decimal::from_str("100.250000000123456789").unwrap(),
            report_id: UUID4::default(),
            ts_last: UnixNanos::from(1_000_000_000),
            ts_init: UnixNanos::from(2_000_000_000),
            venue_position_id: Some(PositionId::from("P-001")),
            avg_px_open: Some(Decimal::from_str("1.23456789123456789").unwrap()),
            avg_px_open_reconciliation: AvgPxReconciliation::OpeningOnly,
            avg_px_open_precision: Some(4),
            liquidation_price,
        };
        let metadata = report.metadata();
        let batch =
            PositionStatusReport::encode_batch(&metadata, std::slice::from_ref(&report)).unwrap();
        let decoded =
            PositionStatusReport::decode_typed_batch(&batch.schema().metadata().into(), batch)
                .unwrap();

        assert_eq!(decoded, vec![report]);
    }

    #[rstest]
    #[case::before_liquidation_price(1)]
    #[case::before_avg_metadata(3)]
    #[case::null_values(0)]
    fn test_position_status_report_decodes_without_optional_metadata(
        #[case] missing_columns: usize,
    ) {
        let report = PositionStatusReport::new(
            AccountId::from("SIM-001"),
            InstrumentId::from("AUDUSD.SIM"),
            PositionSide::Short,
            Quantity::from("100.25"),
            UnixNanos::from(1_000_000_000),
            UnixNanos::from(2_000_000_000),
            None,
            None,
            Some(Decimal::from_str("1.2345").unwrap()),
        );

        let report = if missing_columns == 1 {
            report
                .with_avg_px_open_reconciliation(AvgPxReconciliation::OpeningOnly)
                .with_avg_px_open_precision(4)
        } else {
            report
        };

        let metadata = report.metadata();

        let batch = if missing_columns != 0 {
            encode_batch(
                "PositionStatusReport",
                &metadata,
                [&report],
                &POSITION_STATUS_REPORT_FIELDS
                    [..POSITION_STATUS_REPORT_FIELDS.len() - missing_columns],
            )
            .unwrap()
        } else {
            let mut row = serde_json::to_value(&report).unwrap();
            let object = row.as_object_mut().unwrap();
            object.insert(
                "avg_px_open_reconciliation".to_string(),
                serde_json::Value::Null,
            );
            object.insert("avg_px_open_precision".to_string(), serde_json::Value::Null);
            object.insert("liquidation_price".to_string(), serde_json::Value::Null);
            encode_batch(
                "PositionStatusReport",
                &metadata,
                [&row],
                POSITION_STATUS_REPORT_FIELDS,
            )
            .unwrap()
        };

        let decoded =
            PositionStatusReport::decode_typed_batch(&batch.schema().metadata().into(), batch)
                .unwrap();

        assert_eq!(decoded, vec![report]);
    }

    fn make_mass_status() -> ExecutionMassStatus {
        let mut status = ExecutionMassStatus::new(
            ClientId::from("CLIENT-001"),
            AccountId::from("SIM-001"),
            Venue::from("SIM"),
            UnixNanos::from(5_000_000_000),
            None,
        );

        status.add_fill_reports(vec![make_fill_report()]);
        status
    }

    fn make_mass_status_with_evidence() -> ExecutionMassStatus {
        let mut status = make_mass_status();
        // Shares its venue order ID with the ordinary fill
        status.add_fill_reports(vec![FillReport {
            trade_id: TradeId::from("T-SETTLEMENT"),
            last_qty: Quantity::from("75"),
            last_px: Price::from("0.25000"),
            commission: Money::from("0.50 USD"),
            report_id: UUID4::new(),
            is_settlement: true,
            ..make_fill_report()
        }]);
        status.set_option_deliveries(vec![OptionDelivery {
            close: InstrumentClose::new(
                InstrumentId::from("AUDUSD-C.SIM"),
                Price::from("0.0215"),
                InstrumentCloseType::ContractExpired,
                UnixNanos::from(3_000_000_000),
                UnixNanos::from(4_000_000_000),
            ),
            signed_qty: Decimal::from_str("-0.123456789123456789").unwrap(),
        }]);
        status.set_report_window(Some(UnixNanos::from(500_000_000)), false);
        status
    }

    #[rstest]
    #[case::ordinary_only(make_mass_status())]
    #[case::with_evidence(make_mass_status_with_evidence())]
    fn test_execution_mass_status_round_trip(#[case] report: ExecutionMassStatus) {
        let metadata = report.metadata();
        let batch =
            ExecutionMassStatus::encode_batch(&metadata, std::slice::from_ref(&report)).unwrap();
        let decoded =
            ExecutionMassStatus::decode_typed_batch(&batch.schema().metadata().into(), batch)
                .unwrap();

        assert_eq!(decoded, vec![report]);
    }

    #[rstest]
    fn test_execution_mass_status_legacy_decode_reports_no_evidence() {
        let report = make_mass_status_with_evidence();
        let batch = encode_batch(
            "ExecutionMassStatus",
            &report.metadata(),
            [&report],
            &EXECUTION_MASS_STATUS_FIELDS[..EXECUTION_MASS_STATUS_FIELDS.len() - 4],
        )
        .unwrap();
        let decoded =
            ExecutionMassStatus::decode_typed_batch(&batch.schema().metadata().into(), batch)
                .unwrap();

        let mut expected = ExecutionMassStatus::new(
            report.client_id,
            report.account_id,
            report.venue,
            report.ts_init,
            Some(report.report_id),
        );

        expected.add_fill_reports(report.fill_reports().into_values().flatten().collect());
        expected.set_report_window(None, false);
        assert_eq!(decoded, vec![expected]);
    }

    #[rstest]
    #[case("lookback_start")]
    #[case("reports_complete")]
    #[case("option_deliveries")]
    #[case("position_settlements")]
    fn test_execution_mass_status_decode_rejects_one_missing_added_column(#[case] missing: &str) {
        let report = make_mass_status_with_evidence();
        let batch = ExecutionMassStatus::encode_batch(&report.metadata(), &[report]).unwrap();
        let columns: Vec<_> = (0..batch.num_columns())
            .filter(|&index| batch.schema().field(index).name() != missing)
            .collect();
        let batch = batch.project(&columns).unwrap();

        let error =
            ExecutionMassStatus::decode_typed_batch(&batch.schema().metadata().into(), batch)
                .unwrap_err();

        assert!(matches!(error, EncodingError::MissingColumn(name, _) if name == missing));
    }
}
