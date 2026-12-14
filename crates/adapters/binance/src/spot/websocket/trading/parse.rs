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

//! Parse functions for converting Binance Spot venue types to Nautilus reports.
//!
//! Pure functions that take venue message + instrument + `account_id` + `ts_init`
//! and return Nautilus report types.

use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    enums::{AccountType, LiquiditySide, OrderSide, OrderStatus, OrderType},
    events::AccountState,
    identifiers::{AccountId, InstrumentId, TradeId, VenueOrderId},
    reports::{FillReport, OrderStatusReport},
    types::{Currency, Money, Price},
};
use rust_decimal::Decimal;

use super::user_data::{BinanceSpotAccountPositionMsg, BinanceSpotExecutionReport};
use crate::common::{
    consts::BINANCE_NAUTILUS_SPOT_BROKER_ID,
    encoder::decode_client_order_id,
    enums::{BinanceOrderStatus, BinanceSide},
    parse::{
        account_balance_from_free_locked, parse_millis_or_init, parse_required_decimal,
        parse_required_price_at_precision, parse_required_quantity_at_precision,
    },
};

/// Converts a Binance Spot execution report to a Nautilus order status report.
///
/// # Errors
///
/// Returns an error if report construction fails.
pub fn parse_spot_exec_report_to_order_status(
    msg: &BinanceSpotExecutionReport,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    account_id: AccountId,
    treat_expired_as_canceled: bool,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let client_order_id =
        decode_client_order_id(msg.order_client_order_id(), BINANCE_NAUTILUS_SPOT_BROKER_ID)?;
    let venue_order_id = VenueOrderId::new(msg.order_id.to_string());
    let ts_event = parse_millis_or_init(msg.event_time, "Spot execution event time", ts_init);

    let order_side = match msg.side {
        BinanceSide::Buy => OrderSide::Buy,
        BinanceSide::Sell => OrderSide::Sell,
    };

    let order_status = parse_order_status(msg.order_status, treat_expired_as_canceled)?;
    let order_type = parse_spot_order_type(&msg.order_type)?;
    let time_in_force = msg.time_in_force.to_nautilus_time_in_force()?;

    let quantity =
        parse_required_quantity_at_precision(&msg.original_qty, size_precision, "original_qty")?;
    let filled_qty = parse_required_quantity_at_precision(
        &msg.cumulative_filled_qty,
        size_precision,
        "cumulative_filled_qty",
    )?;
    let price = parse_required_price_at_precision(&msg.price, price_precision, "price")?;

    let filled_qty_decimal =
        parse_required_decimal(&msg.cumulative_filled_qty, "cumulative_filled_qty")?;
    let avg_px = if filled_qty_decimal > Decimal::ZERO {
        let cum_quote = parse_required_decimal(&msg.cumulative_quote_qty, "cumulative_quote_qty")?;
        let avg_px = cum_quote.checked_div(filled_qty_decimal).ok_or_else(|| {
            anyhow::anyhow!(
                "invalid cumulative_quote_qty='{}' for cumulative_filled_qty='{}': division overflow",
                msg.cumulative_quote_qty,
                msg.cumulative_filled_qty,
            )
        })?;
        Some(Price::from_decimal_dp(avg_px, price_precision)?)
    } else {
        None
    };

    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        Some(client_order_id),
        venue_order_id,
        order_side.into(),
        order_type,
        time_in_force,
        order_status,
        quantity,
        filled_qty,
        ts_event,
        ts_event,
        ts_init,
        None, // report_id
    );

    report.price = Some(price);
    report.post_only = msg.order_type == "LIMIT_MAKER";

    let stop_price = parse_required_decimal(&msg.stop_price, "stop_price")?;
    if stop_price > Decimal::ZERO {
        report.trigger_price = Some(parse_required_price_at_precision(
            &msg.stop_price,
            price_precision,
            "stop_price",
        )?);
    }

    if let Some(avg) = avg_px {
        report.avg_px = Some(avg.as_decimal());
    }

    Ok(report)
}

/// Converts a Binance Spot execution report (Trade type) to a Nautilus fill report.
///
/// # Errors
///
/// Returns an error if report construction fails.
pub fn parse_spot_exec_report_to_fill(
    msg: &BinanceSpotExecutionReport,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<FillReport> {
    let client_order_id =
        decode_client_order_id(msg.order_client_order_id(), BINANCE_NAUTILUS_SPOT_BROKER_ID)?;
    let venue_order_id = VenueOrderId::new(msg.order_id.to_string());
    let trade_id = TradeId::new(msg.trade_id.to_string());
    let ts_event = parse_millis_or_init(msg.event_time, "Spot execution event time", ts_init);

    let order_side = match msg.side {
        BinanceSide::Buy => OrderSide::Buy,
        BinanceSide::Sell => OrderSide::Sell,
    };

    let liquidity_side = if msg.is_maker {
        LiquiditySide::Maker
    } else {
        LiquiditySide::Taker
    };

    let last_qty = parse_required_quantity_at_precision(
        &msg.last_filled_qty,
        size_precision,
        "last_filled_qty",
    )?;
    let last_px = parse_required_price_at_precision(
        &msg.last_filled_price,
        price_precision,
        "last_filled_price",
    )?;
    let commission = parse_required_decimal(&msg.commission, "commission")?;
    let commission_currency = msg
        .commission_asset
        .as_ref()
        .map_or_else(Currency::USDT, |a| {
            Currency::get_or_create_crypto(a.as_str())
        });

    Ok(FillReport::new(
        account_id,
        instrument_id,
        venue_order_id,
        trade_id,
        order_side,
        last_qty,
        last_px,
        Money::from_decimal(commission, commission_currency)?,
        liquidity_side,
        Some(client_order_id),
        None, // venue_position_id
        ts_event,
        ts_init,
        None, // report_id
    ))
}

/// Converts a Binance Spot account position update to a Nautilus account state.
///
/// # Errors
///
/// Returns an error if a balance's free and locked amounts overflow when added, or if an amount
/// cannot be represented as money. No account state is returned when any balance fails.
pub fn parse_spot_account_position(
    msg: &BinanceSpotAccountPositionMsg,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<AccountState> {
    let ts_event =
        parse_millis_or_init(msg.event_time, "Spot account position event time", ts_init);

    let mut balances = Vec::with_capacity(msg.balances.len());
    for balance in &msg.balances {
        let currency = Currency::get_or_create_crypto(balance.asset.as_str());
        let account_balance = account_balance_from_free_locked(
            balance.asset.as_str(),
            balance.free,
            balance.locked,
            currency,
        )?;
        balances.push(account_balance);
    }

    Ok(AccountState::new(
        account_id,
        AccountType::Cash,
        balances,
        vec![], // No margins for spot
        true,   // is_reported
        UUID4::new(),
        ts_event,
        ts_init,
        None, // base_currency
    ))
}

fn parse_order_status(
    status: BinanceOrderStatus,
    treat_expired_as_canceled: bool,
) -> anyhow::Result<OrderStatus> {
    Ok(match status {
        BinanceOrderStatus::New | BinanceOrderStatus::PendingNew => OrderStatus::Accepted,
        BinanceOrderStatus::PartiallyFilled => OrderStatus::PartiallyFilled,
        BinanceOrderStatus::Filled
        | BinanceOrderStatus::NewAdl
        | BinanceOrderStatus::NewInsurance => OrderStatus::Filled,
        BinanceOrderStatus::Canceled | BinanceOrderStatus::PendingCancel => OrderStatus::Canceled,
        BinanceOrderStatus::Rejected => OrderStatus::Rejected,
        BinanceOrderStatus::Expired | BinanceOrderStatus::ExpiredInMatch => {
            if treat_expired_as_canceled {
                OrderStatus::Canceled
            } else {
                OrderStatus::Expired
            }
        }
        BinanceOrderStatus::Unknown => anyhow::bail!("unknown Binance Spot order status"),
    })
}

fn parse_spot_order_type(order_type: &str) -> anyhow::Result<OrderType> {
    Ok(match order_type {
        "LIMIT" | "LIMIT_MAKER" => OrderType::Limit,
        "MARKET" => OrderType::Market,
        "STOP_LOSS" => OrderType::StopMarket,
        "STOP_LOSS_LIMIT" => OrderType::StopLimit,
        "TAKE_PROFIT" => OrderType::MarketIfTouched,
        "TAKE_PROFIT_LIMIT" => OrderType::LimitIfTouched,
        _ => anyhow::bail!("unknown Binance Spot order type: {order_type}"),
    })
}

#[cfg(test)]
mod tests {
    use nautilus_model::{enums::TimeInForce, identifiers::ClientOrderId, types::Quantity};
    use rstest::rstest;

    use super::*;
    use crate::{
        common::testing::load_fixture_string,
        spot::websocket::trading::user_data::BinanceSpotExecutionReport,
    };

    const PRICE_PRECISION: u8 = 2;
    const SIZE_PRECISION: u8 = 5;

    fn instrument_id() -> InstrumentId {
        InstrumentId::from("ETHUSDT.BINANCE")
    }

    #[rstest]
    #[case::status("X", "unknown Binance Spot order status")]
    #[case::order_type("o", "unknown Binance Spot order type: UNRECOGNIZED")]
    #[case::tif("f", "unknown Binance time in force")]
    fn test_order_report_rejects_unknown_values(#[case] field: &str, #[case] expected: &str) {
        let json = load_fixture_string("spot/user_data_json/execution_report_new.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value[field] = serde_json::Value::String("UNRECOGNIZED".to_string());
        let msg: BinanceSpotExecutionReport = serde_json::from_value(value).unwrap();

        let error = parse_spot_exec_report_to_order_status(
            &msg,
            InstrumentId::from("ETHUSDT.BINANCE"),
            2,
            5,
            AccountId::from("BINANCE-001"),
            false,
            UnixNanos::default(),
        )
        .unwrap_err();

        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    #[case::as_expired(false, OrderStatus::Expired)]
    #[case::as_canceled(true, OrderStatus::Canceled)]
    fn test_parse_order_status_expired_respects_treat_as_canceled(
        #[case] treat_expired_as_canceled: bool,
        #[case] expected: OrderStatus,
    ) {
        assert_eq!(
            parse_order_status(BinanceOrderStatus::Expired, treat_expired_as_canceled).unwrap(),
            expected,
        );
        assert_eq!(
            parse_order_status(
                BinanceOrderStatus::ExpiredInMatch,
                treat_expired_as_canceled,
            )
            .unwrap(),
            expected,
        );
    }

    #[rstest]
    fn test_parse_execution_report_to_order_status_report() {
        let json = load_fixture_string("spot/user_data_json/execution_report_new.json");
        let msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = parse_spot_exec_report_to_order_status(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            account_id,
            false,
            ts_init,
        )
        .unwrap();

        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, instrument_id());
        assert_eq!(report.order_side, OrderSide::Buy.into());
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.order_type, OrderType::Limit);
        assert_eq!(report.time_in_force, TimeInForce::Gtc);
        assert_eq!(report.venue_order_id, VenueOrderId::new("12345678"));
        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::from("O-20200101-000000-000-000-0")),
        );
        assert_eq!(report.quantity, Quantity::new(1.0, SIZE_PRECISION));
        assert_eq!(report.filled_qty, Quantity::new(0.0, SIZE_PRECISION));
        assert_eq!(report.price, Some(Price::new(2500.0, PRICE_PRECISION)));
        assert!(report.avg_px.is_none());
        assert!(!report.post_only);
        assert!(report.trigger_price.is_none());
        assert_eq!(
            report.ts_accepted,
            UnixNanos::from(1_709_654_400_000_000_000_u64)
        );
        assert_eq!(
            report.ts_last,
            UnixNanos::from(1_709_654_400_000_000_000_u64)
        );
        assert_eq!(report.ts_init, ts_init);
    }

    #[rstest]
    fn test_parse_execution_report_to_order_status_rejects_invalid_quantity() {
        let json = load_fixture_string("spot/user_data_json/execution_report_new.json");
        let mut msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        msg.original_qty = "not-a-number".to_string();
        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = parse_spot_exec_report_to_order_status(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            account_id,
            false,
            ts_init,
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains("original_qty"));
    }

    #[rstest]
    #[case::negative(-1)]
    #[case::overflow(i64::MAX)]
    fn test_parse_execution_report_falls_back_for_invalid_timestamp(#[case] event_time: i64) {
        let json = load_fixture_string("spot/user_data_json/execution_report_new.json");
        let mut msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        msg.event_time = event_time;

        let ts_init = UnixNanos::from(1);
        let report = parse_spot_exec_report_to_order_status(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            AccountId::from("BINANCE-001"),
            false,
            ts_init,
        )
        .unwrap();

        assert_eq!(report.ts_accepted, ts_init);
        assert_eq!(report.ts_last, ts_init);
        assert_eq!(report.ts_init, ts_init);
    }

    #[rstest]
    #[case::empty("", "invalid Binance client order ID ''")]
    #[case::whitespace("   ", "invalid Binance client order ID '   '")]
    #[case::non_ascii("client-é", "invalid Binance client order ID 'client-é'")]
    #[case::malformed_prefixed("x-TD67BGP9-R", "missing raw broker client order ID payload")]
    fn test_parse_execution_report_to_order_status_rejects_invalid_client_order_id(
        #[case] client_order_id: &str,
        #[case] expected: &str,
    ) {
        let json = load_fixture_string("spot/user_data_json/execution_report_new.json");
        let mut msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        msg.client_order_id = client_order_id.to_string();

        let result = parse_spot_exec_report_to_order_status(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            AccountId::from("BINANCE-001"),
            false,
            UnixNanos::from(1_000_000_000_u64),
        );

        assert_eq!(result.unwrap_err().to_string(), expected);
    }

    #[rstest]
    #[case::orig_set(Some("x-TD67BGP9-T0000000000000"), "O-20200101-000000-000-000-0")]
    #[case::orig_empty(Some(""), "web_9f8e7d6c5b4a")]
    #[case::orig_missing(None, "web_9f8e7d6c5b4a")]
    fn test_parse_execution_report_to_order_status_canceled_prefers_orig_client_order_id(
        #[case] original_client_order_id: Option<&str>,
        #[case] expected: &str,
    ) {
        let json = load_fixture_string("spot/user_data_json/execution_report_canceled.json");
        let mut msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        msg.client_order_id = "web_9f8e7d6c5b4a".to_string();
        msg.original_client_order_id = original_client_order_id.map(str::to_string);

        let report = parse_spot_exec_report_to_order_status(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            AccountId::from("BINANCE-001"),
            false,
            UnixNanos::from(1_000_000_000_u64),
        )
        .unwrap();

        assert_eq!(report.client_order_id, Some(ClientOrderId::from(expected)));
    }

    #[rstest]
    fn test_parse_execution_report_limit_maker_sets_post_only() {
        let json = r#"{
            "e":"executionReport","E":1709654400000,"s":"ETHUSDT",
            "c":"x-TD67BGP9-T0000000000000","S":"SELL","o":"LIMIT_MAKER",
            "f":"GTC","q":"0.5","p":"2600.00","P":"0",
            "x":"NEW","X":"NEW","r":"NONE","i":12345679,
            "l":"0","z":"0","L":"0","n":"0","N":null,
            "T":1709654400000,"t":-1,"w":true,"m":false,
            "O":1709654400000,"Z":"0","C":""
        }"#;
        let msg: BinanceSpotExecutionReport = serde_json::from_str(json).unwrap();
        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = parse_spot_exec_report_to_order_status(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            account_id,
            false,
            ts_init,
        )
        .unwrap();

        assert_eq!(report.order_type, OrderType::Limit);
        assert!(report.post_only, "LIMIT_MAKER must set post_only");
    }

    #[rstest]
    fn test_parse_execution_report_partial_fill_computes_avg_px() {
        let json = r#"{
            "e":"executionReport","E":1709654400000,"s":"ETHUSDT",
            "c":"x-TD67BGP9-T0000000000000","S":"BUY","o":"LIMIT",
            "f":"GTC","q":"2.0","p":"2500.00","P":"0",
            "x":"TRADE","X":"PARTIALLY_FILLED","r":"NONE","i":12345678,
            "l":"0.5","z":"0.5","L":"2499.00","n":"0.00100000","N":"ETH",
            "T":1709654400000,"t":98765432,"w":true,"m":false,
            "O":1709654400000,"Z":"1249.50","C":""
        }"#;
        let msg: BinanceSpotExecutionReport = serde_json::from_str(json).unwrap();
        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = parse_spot_exec_report_to_order_status(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            account_id,
            false,
            ts_init,
        )
        .unwrap();

        assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(report.quantity, Quantity::new(2.0, SIZE_PRECISION));
        assert_eq!(report.filled_qty, Quantity::new(0.5, SIZE_PRECISION));

        // avg_px = cum_quote / filled_qty = 1249.50 / 0.5 = 2499.00
        assert_eq!(report.avg_px.unwrap().to_string(), "2499.00");
    }

    #[rstest]
    fn test_parse_execution_report_rejects_overflowing_avg_px() {
        let json = load_fixture_string("spot/user_data_json/execution_report_trade.json");
        let mut msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        msg.cumulative_quote_qty = Decimal::MAX.to_string();
        msg.cumulative_filled_qty = "0.00000001".to_string();
        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = parse_spot_exec_report_to_order_status(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            account_id,
            false,
            ts_init,
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains("cumulative_quote_qty"));
        assert!(error.contains("division overflow"));
    }

    #[rstest]
    fn test_parse_execution_report_stop_loss_has_trigger_price() {
        let json = load_fixture_string("spot/user_data_json/execution_report_stop_loss.json");
        let msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = parse_spot_exec_report_to_order_status(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            account_id,
            false,
            ts_init,
        )
        .unwrap();

        assert_eq!(report.order_type, OrderType::StopLimit);
        assert_eq!(report.order_side, OrderSide::Sell.into());
        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::from("O-20200101-000000-000-000-1")),
        );
        assert_eq!(
            report.trigger_price,
            Some(Price::new(2450.0, PRICE_PRECISION))
        );
        assert_eq!(report.price, Some(Price::new(2400.0, PRICE_PRECISION)));
    }

    #[rstest]
    fn test_parse_execution_report_to_fill_report() {
        let json = load_fixture_string("spot/user_data_json/execution_report_trade.json");
        let msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = parse_spot_exec_report_to_fill(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            account_id,
            ts_init,
        )
        .unwrap();

        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, instrument_id());
        assert_eq!(report.order_side, OrderSide::Buy);
        assert_eq!(report.liquidity_side, LiquiditySide::Maker);
        assert_eq!(report.trade_id, TradeId::new("98765432"));
        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::from("O-20200101-000000-000-000-0")),
        );
    }

    #[rstest]
    fn test_parse_execution_report_to_fill_rejects_invalid_commission() {
        let json = load_fixture_string("spot/user_data_json/execution_report_trade.json");
        let mut msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        msg.commission = "not-a-number".to_string();
        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = parse_spot_exec_report_to_fill(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            account_id,
            ts_init,
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains("commission"));
    }

    #[rstest]
    fn test_parse_execution_report_to_fill_rejects_invalid_client_order_id() {
        let json = load_fixture_string("spot/user_data_json/execution_report_trade.json");
        let mut msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        msg.client_order_id = "x-TD67BGP9-Tinvalid".to_string();

        let result = parse_spot_exec_report_to_fill(
            &msg,
            instrument_id(),
            PRICE_PRECISION,
            SIZE_PRECISION,
            AccountId::from("BINANCE-001"),
            UnixNanos::from(1_000_000_000_u64),
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            "invalid O-format broker client order ID payload length"
        );
    }

    #[rstest]
    fn test_parse_account_position() {
        let json = load_fixture_string("spot/user_data_json/account_position.json");
        let msg: BinanceSpotAccountPositionMsg = serde_json::from_str(&json).unwrap();
        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let state = parse_spot_account_position(&msg, account_id, ts_init).unwrap();

        assert_eq!(state.account_id, account_id);
        assert_eq!(state.account_type, AccountType::Cash);
        assert!(state.is_reported);
        assert_eq!(state.balances.len(), 2);
        assert_eq!(state.balances[0].total.as_decimal(), Decimal::from(12_500));
        assert_eq!(state.balances[0].locked.as_decimal(), Decimal::from(2_500));
        assert_eq!(state.balances[1].total.as_decimal(), Decimal::from(5));
        assert_eq!(state.balances[1].locked.as_decimal(), Decimal::ZERO);
    }

    #[rstest]
    fn test_parse_account_position_rejects_unrepresentable_sibling() {
        let json = r#"{
            "e": "outboundAccountPosition",
            "E": 1700000000000,
            "u": 1700000000000,
            "B": [
                {"a": "BTC", "f": "1.00000000", "l": "0.00000000"},
                {"a": "ETH", "f": "9223372036854775807", "l": "0"}
            ]
        }"#;
        let msg: BinanceSpotAccountPositionMsg = serde_json::from_str(json).unwrap();

        let err = parse_spot_account_position(
            &msg,
            AccountId::from("BINANCE-001"),
            UnixNanos::from(1_000_000_000_u64),
        )
        .unwrap_err();

        assert!(err.to_string().contains("ETH"));
    }

    #[rstest]
    fn test_parse_account_position_rejects_addition_overflow() {
        let json = r#"{
            "e": "outboundAccountPosition",
            "E": 1700000000000,
            "u": 1700000000000,
            "B": [{
                "a": "BTC",
                "f": "79228162514264337593543950335",
                "l": "1"
            }]
        }"#;
        let msg: BinanceSpotAccountPositionMsg = serde_json::from_str(json).unwrap();

        let err = parse_spot_account_position(
            &msg,
            AccountId::from("BINANCE-001"),
            UnixNanos::from(1_000_000_000_u64),
        )
        .unwrap_err();

        assert!(err.to_string().contains("BTC"));
        assert!(err.to_string().contains("overflow"));
    }

    // Regression for the #3867 bug class: WS `free` and `locked` with more decimal places
    // than the asset's currency precision used to trip the invariant when Money::new rounded
    // each side independently.
    #[rstest]
    fn test_parse_account_position_precision_drift() {
        let json = r#"{
            "e": "outboundAccountPosition",
            "E": 1700000000000,
            "u": 1700000000000,
            "B": [{
                "a": "ETH",
                "f": "9.999999994999",
                "l": "0.000000040000"
            }]
        }"#;
        let msg: BinanceSpotAccountPositionMsg = serde_json::from_str(json).unwrap();
        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let state = parse_spot_account_position(&msg, account_id, ts_init).unwrap();

        assert_eq!(state.balances.len(), 1);
        let balance = &state.balances[0];
        assert_eq!(balance.total, balance.locked + balance.free);
    }
}
