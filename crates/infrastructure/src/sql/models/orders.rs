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

use std::{fmt::Display, str::FromStr};

use indexmap::IndexMap;
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    enums::{LiquiditySide, OrderSide, OrderType},
    events::{
        OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled, OrderDenied,
        OrderEmulated, OrderEventAny, OrderExpired, OrderFillVoided, OrderFilled, OrderInitialized,
        OrderModifyDenied, OrderModifyRejected, OrderPendingCancel, OrderPendingUpdate,
        OrderRejected, OrderReleased, OrderSnapshot, OrderSubmitted, OrderTriggered, OrderUpdated,
    },
    identifiers::{
        AccountId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId, PositionId,
        StrategyId, TradeId, TraderId, VenueOrderId,
    },
    types::{Currency, Price, Quantity},
};
use rust_decimal::Decimal;
use sqlx::{FromRow, Row, postgres::PgRow};
use ustr::Ustr;

use crate::sql::models::{
    decode_column_error, decode_money, enums::TrailingOffsetTypePg, read_optional_parsed,
    read_optional_parsed_with, read_parsed, read_parsed_with,
};

pub(crate) const NO_TRIGGER: &str = "NO_TRIGGER";
pub(crate) const NO_CONTINGENCY: &str = "NO_CONTINGENCY";

#[derive(Debug)]
pub struct OrderEventAnyRow(pub OrderEventAny);

#[derive(Debug)]
pub struct OrderAcceptedRow(pub OrderAccepted);

#[derive(Debug)]
pub struct OrderCancelDeniedRow(pub OrderCancelDenied);

#[derive(Debug)]
pub struct OrderCancelRejectedRow(pub OrderCancelRejected);

#[derive(Debug)]
pub struct OrderCanceledRow(pub OrderCanceled);

#[derive(Debug)]
pub struct OrderDeniedRow(pub OrderDenied);

#[derive(Debug)]
pub struct OrderEmulatedRow(pub OrderEmulated);

#[derive(Debug)]
pub struct OrderExpiredRow(pub OrderExpired);

#[derive(Debug)]
pub struct OrderFilledRow(pub OrderFilled);

#[derive(Debug)]
pub struct OrderFillVoidedRow(pub OrderFillVoided);

#[derive(Debug)]
pub struct OrderInitializedRow(pub OrderInitialized);

#[derive(Debug)]
pub struct OrderModifyDeniedRow(pub OrderModifyDenied);

#[derive(Debug)]
pub struct OrderModifyRejectedRow(pub OrderModifyRejected);

#[derive(Debug)]
pub struct OrderPendingCancelRow(pub OrderPendingCancel);

#[derive(Debug)]
pub struct OrderPendingUpdateRow(pub OrderPendingUpdate);

#[derive(Debug)]
pub struct OrderRejectedRow(pub OrderRejected);

#[derive(Debug)]
pub struct OrderReleasedRow(pub OrderReleased);

#[derive(Debug)]
pub struct OrderSubmittedRow(pub OrderSubmitted);

#[derive(Debug)]
pub struct OrderTriggeredRow(pub OrderTriggered);

#[derive(Debug)]
pub struct OrderUpdatedRow(pub OrderUpdated);

#[derive(Debug)]
pub struct OrderSnapshotRow(pub OrderSnapshot);

impl<'r> FromRow<'r, PgRow> for OrderEventAnyRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let kind = row.try_get::<&str, _>("kind")?;
        match kind {
            "OrderAccepted" => {
                let row = OrderAcceptedRow::from_row(row)?;
                Ok(Self(OrderEventAny::Accepted(row.0)))
            }
            "OrderCancelDenied" => {
                let row = OrderCancelDeniedRow::from_row(row)?;
                Ok(Self(OrderEventAny::CancelDenied(row.0)))
            }
            "OrderCancelRejected" => {
                let row = OrderCancelRejectedRow::from_row(row)?;
                Ok(Self(OrderEventAny::CancelRejected(row.0)))
            }
            "OrderCanceled" => {
                let row = OrderCanceledRow::from_row(row)?;
                Ok(Self(OrderEventAny::Canceled(row.0)))
            }
            "OrderDenied" => {
                let row = OrderDeniedRow::from_row(row)?;
                Ok(Self(OrderEventAny::Denied(row.0)))
            }
            "OrderEmulated" => {
                let row = OrderEmulatedRow::from_row(row)?;
                Ok(Self(OrderEventAny::Emulated(row.0)))
            }
            "OrderExpired" => {
                let row = OrderExpiredRow::from_row(row)?;
                Ok(Self(OrderEventAny::Expired(row.0)))
            }
            "OrderFillVoided" => {
                let row = OrderFillVoidedRow::from_row(row)?;
                Ok(Self(OrderEventAny::FillVoided(row.0)))
            }
            "OrderFilled" => {
                let row = OrderFilledRow::from_row(row)?;
                Ok(Self(OrderEventAny::Filled(row.0)))
            }
            "OrderInitialized" => {
                let row = OrderInitializedRow::from_row(row)?;
                Ok(Self(OrderEventAny::Initialized(row.0)))
            }
            "OrderModifyDenied" => {
                let row = OrderModifyDeniedRow::from_row(row)?;
                Ok(Self(OrderEventAny::ModifyDenied(row.0)))
            }
            "OrderModifyRejected" => {
                let row = OrderModifyRejectedRow::from_row(row)?;
                Ok(Self(OrderEventAny::ModifyRejected(row.0)))
            }
            "OrderPendingCancel" => {
                let row = OrderPendingCancelRow::from_row(row)?;
                Ok(Self(OrderEventAny::PendingCancel(row.0)))
            }
            "OrderPendingUpdate" => {
                let row = OrderPendingUpdateRow::from_row(row)?;
                Ok(Self(OrderEventAny::PendingUpdate(row.0)))
            }
            "OrderRejected" => {
                let row = OrderRejectedRow::from_row(row)?;
                Ok(Self(OrderEventAny::Rejected(row.0)))
            }
            "OrderReleased" => {
                let row = OrderReleasedRow::from_row(row)?;
                Ok(Self(OrderEventAny::Released(row.0)))
            }
            "OrderSubmitted" => {
                let row = OrderSubmittedRow::from_row(row)?;
                Ok(Self(OrderEventAny::Submitted(row.0)))
            }
            "OrderTriggered" => {
                let row = OrderTriggeredRow::from_row(row)?;
                Ok(Self(OrderEventAny::Triggered(row.0)))
            }
            "OrderUpdated" => {
                let row = OrderUpdatedRow::from_row(row)?;
                Ok(Self(OrderEventAny::Updated(row.0)))
            }
            _ => Err(sqlx::Error::Decode(
                format!("Unknown order event kind: {kind} in Postgres transformation").into(),
            )),
        }
    }
}

impl<'r> FromRow<'r, PgRow> for OrderInitializedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let event_id = read_parsed(row, "id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let order_type = read_parsed(row, "order_type")?;
        let order_side = read_parsed(row, "order_side")?;
        let quantity = read_parsed(row, "quantity")?;
        let time_in_force = read_parsed(row, "time_in_force")?;
        let post_only = row.try_get::<bool, _>("post_only")?;
        let reduce_only = row.try_get::<bool, _>("reduce_only")?;
        let quote_quantity = row.try_get::<bool, _>("quote_quantity")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let price = read_optional_parsed(row, "price")?;
        let activation_price = read_optional_parsed(row, "activation_price")?;
        let trigger_price = read_optional_parsed(row, "trigger_price")?;
        let trigger_type = read_optional_order_enum(row, "trigger_type", NO_TRIGGER)?;
        let limit_offset = read_optional_parsed(row, "limit_offset")?;
        let trailing_offset = read_optional_parsed(row, "trailing_offset")?;
        let trailing_offset_type = row
            .try_get::<Option<TrailingOffsetTypePg>, _>("trailing_offset_type")?
            .and_then(|value| value.0);
        let expire_time = read_optional_parsed(row, "expire_time")?;
        let display_qty = read_optional_parsed(row, "display_qty")?;
        let emulation_trigger = read_optional_order_enum(row, "emulation_trigger", NO_TRIGGER)?;
        let trigger_instrument_id = read_optional_parsed(row, "trigger_instrument_id")?;
        let contingency_type = read_optional_order_enum(row, "contingency_type", NO_CONTINGENCY)?;
        let order_list_id =
            read_optional_parsed_with(row, "order_list_id", OrderListId::new_checked)?;
        let linked_order_ids = read_linked_order_ids(row)?;
        let parent_order_id =
            read_optional_parsed_with(row, "parent_order_id", ClientOrderId::new_checked)?;
        let exec_algorithm_id =
            read_optional_parsed_with(row, "exec_algorithm_id", ExecAlgorithmId::new_checked)?;
        let exec_algorithm_params = read_string_map(row, "exec_algorithm_params")?;
        let exec_spawn_id =
            read_optional_parsed_with(row, "exec_spawn_id", ClientOrderId::new_checked)?;
        let tags = tags_from_row(row);
        let mut order_event = OrderInitialized::new_checked(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            order_type,
            quantity,
            time_in_force,
            post_only,
            reduce_only,
            quote_quantity,
            reconciliation,
            event_id,
            ts_event,
            ts_init,
            price,
            activation_price,
            trigger_price,
            trigger_type,
            limit_offset,
            trailing_offset,
            trailing_offset_type,
            expire_time,
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            contingency_type,
            order_list_id,
            linked_order_ids,
            parent_order_id,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
        )
        .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
        order_event.causation_id = causation_id_from_row(row)?;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderAcceptedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let event_id = read_parsed(row, "id")?;
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let venue_order_id = read_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_parsed_with(row, "account_id", AccountId::new_checked)?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderAccepted::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            account_id,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderCancelDeniedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let reason = row.try_get::<&str, _>("reason").map(Ustr::from)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let venue_order_id =
            read_optional_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_optional_parsed_with(row, "account_id", AccountId::new_checked)?;
        let causation_id = causation_id_from_row(row)?;

        let mut order_event = OrderCancelDenied::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            reason,
            event_id,
            ts_event,
            ts_init,
            venue_order_id,
            account_id,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderCancelRejectedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let reason = row.try_get::<&str, _>("reason").map(Ustr::from)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let venue_order_id =
            read_optional_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_optional_parsed_with(row, "account_id", AccountId::new_checked)?;
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderCancelRejected::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            reason,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
            venue_order_id,
            account_id,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderCanceledRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let venue_order_id =
            read_optional_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_optional_parsed_with(row, "account_id", AccountId::new_checked)?;
        let reason = row.try_get::<Option<&str>, _>("reason")?.map(Ustr::from);
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderCanceled::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
            venue_order_id,
            account_id,
            reason,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderDeniedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reason = row.try_get::<&str, _>("reason").map(Ustr::from)?;
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderDenied::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            reason,
            event_id,
            ts_event,
            ts_init,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderEmulatedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderEmulated::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            event_id,
            ts_event,
            ts_init,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderExpiredRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let venue_order_id =
            read_optional_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_optional_parsed_with(row, "account_id", AccountId::new_checked)?;
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderExpired::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
            venue_order_id,
            account_id,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderFilledRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let event_id = read_fill_column(row, "id", UUID4::from_str)?;
        let trader_id = read_fill_column(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_fill_column(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_fill_column(row, "instrument_id", InstrumentId::from_str)?;
        let client_order_id = read_fill_column(row, "client_order_id", ClientOrderId::new_checked)?;
        let venue_order_id = read_fill_column(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_fill_column(row, "account_id", AccountId::new_checked)?;
        let trade_id = read_fill_column(row, "trade_id", TradeId::new_checked)?;
        let order_side = read_fill_column(row, "order_side", OrderSide::from_str)?;
        let order_type = read_fill_column(row, "order_type", OrderType::from_str)?;
        let last_px = read_fill_column(row, "last_px", Price::from_str)?;
        let last_qty = read_fill_column(row, "last_qty", Quantity::from_str)?;
        let currency = read_fill_column(row, "currency", Currency::from_str)?;
        let liquidity_side = read_fill_column(row, "liquidity_side", LiquiditySide::from_str)?;
        let ts_event = read_fill_column(row, "ts_event", UnixNanos::from_str)?;
        let ts_init = read_fill_column(row, "ts_init", UnixNanos::from_str)?;

        let position_id = row
            .try_get::<Option<&str>, _>("position_id")?
            .map(PositionId::new_checked)
            .transpose()
            .map_err(|e| sqlx::Error::ColumnDecode {
                index: "position_id".to_string(),
                source: e.to_string().into(),
            })?;

        let commission = row
            .try_get::<Option<&str>, _>("commission")?
            .map(|value| decode_money(value, "commission"))
            .transpose()?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let info = read_string_map(row, "info")?;
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderFilled::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            account_id,
            trade_id,
            order_side,
            order_type,
            last_qty,
            last_px,
            currency,
            liquidity_side,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
            position_id,
            commission,
            info,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

fn read_fill_column<'r, T, E: Display>(
    row: &'r PgRow,
    column: &str,
    decode: impl FnOnce(&'r str) -> Result<T, E>,
) -> Result<T, sqlx::Error> {
    decode(row.try_get(column)?).map_err(|e| sqlx::Error::ColumnDecode {
        index: column.to_string(),
        source: e.to_string().into(),
    })
}

impl<'r> FromRow<'r, PgRow> for OrderFillVoidedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let event_id = read_parsed(row, "id")?;
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let venue_order_id = read_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_parsed_with(row, "account_id", AccountId::new_checked)?;

        let correction_id = row
            .try_get::<Option<&str>, _>("correction_id")?
            .map(Ustr::from)
            .ok_or_else(|| {
                sqlx::Error::Decode(
                    "OrderFillVoided row has no correction_id; it predates the column and \
                     the value cannot be recovered"
                        .into(),
                )
            })?;

        let trade_id = read_parsed_with(row, "trade_id", TradeId::new_checked)?;
        let voided_qty = read_parsed(row, "quantity")?;
        let commission_voided = row
            .try_get::<Option<&str>, _>("commission")?
            .map(|value| decode_money(value, "commission"))
            .transpose()?;
        let order_side = read_parsed(row, "order_side")?;
        let order_type = read_parsed(row, "order_type")?;
        let last_px = read_parsed(row, "last_px")?;
        let currency = read_parsed(row, "currency")?;
        let liquidity_side = read_parsed(row, "liquidity_side")?;
        let position_id = read_optional_parsed_with(row, "position_id", PositionId::new_checked)?;
        let reason = row.try_get::<Option<&str>, _>("reason")?.map(Ustr::from);
        let info = read_string_map(row, "info")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let is_reopened = row
            .try_get::<Option<bool>, _>("is_reopened")?
            .unwrap_or(false);
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderFillVoided::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            account_id,
            correction_id,
            trade_id,
            voided_qty,
            commission_voided,
            order_side,
            order_type,
            last_px,
            currency,
            liquidity_side,
            position_id,
            reason,
            info,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
            is_reopened,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderModifyDeniedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let reason = row.try_get::<&str, _>("reason").map(Ustr::from)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let venue_order_id =
            read_optional_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_optional_parsed_with(row, "account_id", AccountId::new_checked)?;
        let causation_id = causation_id_from_row(row)?;

        let mut order_event = OrderModifyDenied::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            reason,
            event_id,
            ts_event,
            ts_init,
            venue_order_id,
            account_id,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderModifyRejectedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let reason = row.try_get::<&str, _>("reason").map(Ustr::from)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let venue_order_id =
            read_optional_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_optional_parsed_with(row, "account_id", AccountId::new_checked)?;
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderModifyRejected::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            reason,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
            venue_order_id,
            account_id,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderPendingCancelRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let venue_order_id =
            read_optional_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_optional_parsed_with(row, "account_id", AccountId::new_checked)?;
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderPendingCancel::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            account_id,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
            venue_order_id,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderPendingUpdateRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let venue_order_id =
            read_optional_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_optional_parsed_with(row, "account_id", AccountId::new_checked)?;
        let causation_id = causation_id_from_row(row)?;
        let quantity = read_optional_parsed(row, "quantity")?;

        let order_event = OrderPendingUpdate::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            account_id,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
            venue_order_id,
            quantity,
        )
        .with_causation_id(causation_id);
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderRejectedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let account_id = read_parsed_with(row, "account_id", AccountId::new_checked)?;
        let reason = row.try_get::<&str, _>("reason").map(Ustr::from)?;
        // Rows written before this column existed decode as NULL; false is its meaning
        let due_post_only = row
            .try_get::<Option<bool>, _>("due_post_only")?
            .unwrap_or(false);
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderRejected::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            account_id,
            reason,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
            due_post_only,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderReleasedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;

        let released_price = read_optional_parsed(row, "released_price")?.ok_or_else(|| {
            sqlx::Error::Decode(
                "OrderReleased row has no released_price; it predates the column and \
                     the value cannot be recovered"
                    .into(),
            )
        })?;

        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderReleased::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            released_price,
            event_id,
            ts_event,
            ts_init,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderSubmittedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let account_id = read_parsed_with(row, "account_id", AccountId::new_checked)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderSubmitted::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            account_id,
            event_id,
            ts_event,
            ts_init,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderTriggeredRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let venue_order_id =
            read_optional_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_optional_parsed_with(row, "account_id", AccountId::new_checked)?;
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderTriggered::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
            venue_order_id,
            account_id,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderUpdatedRow {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let event_id = read_parsed(row, "id")?;
        let ts_event = read_parsed(row, "ts_event")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let reconciliation = row.try_get::<bool, _>("reconciliation")?;
        let venue_order_id =
            read_optional_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let account_id = read_optional_parsed_with(row, "account_id", AccountId::new_checked)?;
        let quantity = read_parsed(row, "quantity")?;
        let price = read_optional_parsed(row, "price")?;
        let trigger_price = read_optional_parsed(row, "trigger_price")?;
        let protection_price = read_optional_parsed(row, "protection_price")?;
        let is_quote_quantity = row.try_get::<bool, _>("quote_quantity")?;
        let causation_id = causation_id_from_row(row)?;
        let mut order_event = OrderUpdated::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            quantity,
            event_id,
            ts_event,
            ts_init,
            reconciliation,
            venue_order_id,
            account_id,
            price,
            trigger_price,
            protection_price,
            is_quote_quantity,
        );
        order_event.causation_id = causation_id;
        Ok(Self(order_event))
    }
}

impl<'r> FromRow<'r, PgRow> for OrderSnapshotRow {
    #[expect(
        clippy::too_many_lines,
        reason = "SQL row mapping mirrors the full order snapshot constructor"
    )]
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let trader_id = read_parsed_with(row, "trader_id", TraderId::new_checked)?;
        let strategy_id = read_parsed_with(row, "strategy_id", StrategyId::new_checked)?;
        let instrument_id = read_parsed(row, "instrument_id")?;
        let client_order_id = read_parsed_with(row, "client_order_id", ClientOrderId::new_checked)?;
        let venue_order_id =
            read_optional_parsed_with(row, "venue_order_id", VenueOrderId::new_checked)?;
        let position_id = read_optional_parsed_with(row, "position_id", PositionId::new_checked)?;
        let account_id = read_optional_parsed_with(row, "account_id", AccountId::new_checked)?;
        let last_trade_id = read_optional_parsed_with(row, "last_trade_id", TradeId::new_checked)?;
        let order_type = read_parsed(row, "order_type")?;
        let order_side = read_parsed(row, "order_side")?;
        let quantity = read_parsed(row, "quantity")?;
        let price = read_optional_parsed(row, "price")?;
        let activation_price = read_optional_parsed(row, "activation_price")?;
        let trigger_price = read_optional_parsed(row, "trigger_price")?;
        let trigger_type = read_optional_order_enum(row, "trigger_type", NO_TRIGGER)?;
        let limit_offset = read_optional_parsed(row, "limit_offset")?;
        let trailing_offset = read_optional_parsed(row, "trailing_offset")?;
        let trailing_offset_type = row
            .try_get::<Option<TrailingOffsetTypePg>, _>("trailing_offset_type")?
            .and_then(|value| value.0);
        let time_in_force = read_parsed(row, "time_in_force")?;
        let expire_time = read_optional_parsed(row, "expire_time")?;
        let filled_qty = read_parsed(row, "filled_qty")?;
        let liquidity_side = read_optional_parsed(row, "liquidity_side")?;
        let avg_px = row.try_get::<Option<Decimal>, _>("avg_px")?;
        let slippage = row.try_get::<Option<Decimal>, _>("slippage")?;
        let commissions = row
            .try_get::<Option<Vec<String>>, _>("commissions")?
            .unwrap_or_default()
            .into_iter()
            .map(|value| decode_money(&value, "commissions"))
            .collect::<Result<Vec<_>, _>>()?;
        let status = read_parsed(row, "status")?;
        let is_post_only = row.try_get::<bool, _>("is_post_only")?;
        let is_reduce_only = row.try_get::<bool, _>("is_reduce_only")?;
        let is_quote_quantity = row.try_get::<bool, _>("is_quote_quantity")?;
        let display_qty = read_optional_parsed(row, "display_qty")?;
        let emulation_trigger = read_optional_order_enum(row, "emulation_trigger", NO_TRIGGER)?;
        let trigger_instrument_id = read_optional_parsed(row, "trigger_instrument_id")?;
        let contingency_type = read_optional_order_enum(row, "contingency_type", NO_CONTINGENCY)?;
        let order_list_id =
            read_optional_parsed_with(row, "order_list_id", OrderListId::new_checked)?;
        let linked_order_ids = read_linked_order_ids(row)?;
        let parent_order_id =
            read_optional_parsed_with(row, "parent_order_id", ClientOrderId::new_checked)?;
        let exec_algorithm_id =
            read_optional_parsed_with(row, "exec_algorithm_id", ExecAlgorithmId::new_checked)?;
        let exec_algorithm_params = read_string_map(row, "exec_algorithm_params")?;
        let exec_spawn_id =
            read_optional_parsed_with(row, "exec_spawn_id", ClientOrderId::new_checked)?;
        let tags = tags_from_row(row);
        let init_id = read_parsed(row, "init_id")?;
        let ts_init = read_parsed(row, "ts_init")?;
        let ts_last = read_parsed(row, "ts_last")?;

        let snapshot = OrderSnapshot {
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            position_id,
            account_id,
            last_trade_id,
            order_type,
            order_side,
            quantity,
            price,
            activation_price,
            trigger_price,
            trigger_type,
            limit_offset,
            trailing_offset,
            trailing_offset_type,
            time_in_force,
            expire_time,
            filled_qty,
            liquidity_side,
            avg_px,
            slippage,
            commissions,
            status,
            is_post_only,
            is_reduce_only,
            is_quote_quantity,
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            contingency_type,
            order_list_id,
            linked_order_ids,
            parent_order_id,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
            init_id,
            ts_init,
            ts_last,
            causation_id: None,
        };

        Ok(Self(snapshot))
    }
}

fn causation_id_from_row(row: &PgRow) -> Result<Option<UUID4>, sqlx::Error> {
    read_optional_parsed(row, "causation_id")
}

fn read_string_map(row: &PgRow, column: &str) -> Result<Option<IndexMap<Ustr, Ustr>>, sqlx::Error> {
    let value = row.try_get::<Option<serde_json::Value>, _>(column)?;

    let Some(value) = value else {
        return Ok(None);
    };

    let decoded: IndexMap<String, String> =
        serde_json::from_value(value).map_err(|e| decode_column_error(column, e))?;

    Ok(Some(
        decoded
            .into_iter()
            .map(|(k, v)| (Ustr::from(k.as_str()), Ustr::from(v.as_str())))
            .collect(),
    ))
}

fn tags_from_row(row: &PgRow) -> Option<Vec<Ustr>> {
    row.try_get::<Vec<String>, _>("tags")
        .ok()
        .map(|tags| tags.iter().map(|tag| Ustr::from(tag.as_str())).collect())
}

fn read_linked_order_ids(row: &PgRow) -> Result<Option<Vec<ClientOrderId>>, sqlx::Error> {
    row.try_get::<Option<Vec<String>>, _>("linked_order_ids")?
        .map(|ids| {
            ids.into_iter()
                .map(ClientOrderId::new_checked)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| decode_column_error("linked_order_ids", e))
        })
        .transpose()
}

fn read_optional_order_enum<T>(
    row: &PgRow,
    column: &str,
    absent: &str,
) -> Result<Option<T>, sqlx::Error>
where
    T: FromStr,
    T::Err: Display,
{
    let value = row.try_get(column)?;
    parse_optional_order_enum(value, absent).map_err(|e| decode_column_error(column, e))
}

fn parse_optional_order_enum<T: FromStr>(
    value: Option<&str>,
    absent: &str,
) -> Result<Option<T>, T::Err> {
    value
        .filter(|value| !value.eq_ignore_ascii_case(absent))
        .map(T::from_str)
        .transpose()
}

#[cfg(test)]
mod tests {
    use nautilus_model::enums::{ContingencyType, TriggerType};
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(None, None)]
    #[case(Some(NO_TRIGGER), None)]
    #[case(Some("LAST_PRICE"), Some(TriggerType::LastPrice))]
    fn test_parse_trigger_type_accepts_legacy_absence(
        #[case] value: Option<&str>,
        #[case] expected: Option<TriggerType>,
    ) {
        assert_eq!(parse_optional_order_enum(value, NO_TRIGGER), Ok(expected));
    }

    #[rstest]
    #[case(None, None)]
    #[case(Some(NO_CONTINGENCY), None)]
    #[case(Some("OCO"), Some(ContingencyType::Oco))]
    fn test_parse_contingency_type_accepts_legacy_absence(
        #[case] value: Option<&str>,
        #[case] expected: Option<ContingencyType>,
    ) {
        assert_eq!(
            parse_optional_order_enum(value, NO_CONTINGENCY),
            Ok(expected)
        );
    }
}
