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

//! Order transformation utilities for converting Nautilus orders to IB orders.

use std::str::FromStr;

use ibapi::orders::{Action, Order as IBOrder, TimeInForce};
use nautilus_core::UnixNanos;
use nautilus_model::{
    enums::{
        OrderSide, OrderType as NautilusOrderType, TimeInForce as NautilusTimeInForce, TriggerType,
    },
    orders::{Order as NautilusOrder, any::OrderAny},
    types::{Price, Quantity},
};
use rust_decimal::{Decimal, prelude::ToPrimitive};

use crate::{
    common::enums::{IbAction, IbOrderType, IbTimeInForce, IbTriggerMethod},
    providers::instruments::InteractiveBrokersInstrumentProvider,
};

mod policy;
mod tags;

use self::{
    policy::{
        apply_display_quantity_policy, apply_expire_time_policy, apply_quantity_policy,
        apply_trailing_order_policy,
    },
    tags::apply_ib_order_tags,
};

/// Transform a Nautilus order to an IB order.
///
/// # Errors
///
/// Returns an error if the transformation fails.
pub fn nautilus_order_to_ib_order(
    order: &OrderAny,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
    order_id: i32,
    order_ref: &str,
) -> anyhow::Result<IBOrder> {
    let action = match order.order_side() {
        OrderSide::Buy => Action::Buy,
        OrderSide::Sell => Action::Sell,
    };

    let quantity = order.quantity().as_f64();
    let price_magnifier = instrument_provider.get_price_magnifier(&order.instrument_id());

    let (order_type, limit_price, aux_price) = transform_order_type(
        order.order_type(),
        order.time_in_force(),
        order.price(),
        order.trigger_price(),
        price_magnifier,
    );
    let tif = transform_time_in_force(order.time_in_force());

    let mut ib_order = IBOrder {
        order_id,
        action,
        total_quantity: quantity,
        order_type: order_type.to_string(),
        limit_price,
        aux_price,
        tif,
        order_ref: order_ref.to_string(),
        account: String::new(),
        ..Default::default()
    };

    apply_expire_time_policy(&mut ib_order, order);
    apply_trailing_order_policy(&mut ib_order, order, price_magnifier)?;
    apply_display_quantity_policy(&mut ib_order, order);

    apply_ib_order_tags(&mut ib_order, order.tags())?;

    // Tracking checks each execution against the Nautilus side, so a tag may change the IB
    // action only within that side (for example SELL to SSHORT)
    let tagged_action = IbAction::from(ib_order.action);
    if tagged_action.order_side() != order.order_side() {
        anyhow::bail!(
            "IBOrderTags action {tagged_action} conflicts with the {} order side",
            order.order_side(),
        );
    }

    // Runs after the tags so it validates the order type IB receives
    apply_quantity_policy(&mut ib_order, order, instrument_provider)?;
    clear_full_display_size(&mut ib_order);

    Ok(ib_order)
}

/// Returns the display size that `order` requests, which may show its full quantity.
pub(super) fn requested_display_size(order: &OrderAny) -> anyhow::Result<Option<i32>> {
    let mut ib_order = IBOrder {
        display_size: order.display_qty().map(convert_display_qty),
        ..Default::default()
    };

    apply_ib_order_tags(&mut ib_order, order.tags())?;

    Ok(ib_order.display_size)
}

/// Clears a display size that shows the full order quantity.
pub(super) fn clear_full_display_size(ib_order: &mut IBOrder) {
    if ib_order
        .display_size
        .is_some_and(|size| f64::from(size) >= ib_order.total_quantity)
    {
        ib_order.display_size = IBOrder::default().display_size;
    }
}

/// Transform Nautilus order type to IB order type string and prices.
fn transform_order_type(
    order_type: NautilusOrderType,
    time_in_force: NautilusTimeInForce,
    price: Option<Price>,
    trigger_price: Option<Price>,
    price_magnifier: i32,
) -> (&'static str, Option<f64>, Option<f64>) {
    let ib_order_type = IbOrderType::from_nautilus(order_type, time_in_force);

    let (limit_price, aux_price) = match order_type {
        NautilusOrderType::Market | NautilusOrderType::MarketToLimit => (None, None),
        NautilusOrderType::Limit => (convert_price_opt(price, price_magnifier), None),
        NautilusOrderType::StopMarket | NautilusOrderType::MarketIfTouched => {
            (None, convert_price_opt(trigger_price, price_magnifier))
        }
        NautilusOrderType::StopLimit | NautilusOrderType::LimitIfTouched => (
            convert_price_opt(price, price_magnifier),
            convert_price_opt(trigger_price, price_magnifier),
        ),
        NautilusOrderType::TrailingStopMarket => (None, None),
        NautilusOrderType::TrailingStopLimit => (convert_price_opt(price, price_magnifier), None),
    };

    (ib_order_type.as_str(), limit_price, aux_price)
}

/// Transform Nautilus time in force to IB time in force.
fn transform_time_in_force(tif: NautilusTimeInForce) -> TimeInForce {
    IbTimeInForce::from_nautilus(tif).ibapi_time_in_force()
}

pub(super) fn format_ib_datetime(value: UnixNanos) -> String {
    value
        .to_datetime_utc()
        .strftime("%Y%m%d %H:%M:%S UTC")
        .to_string()
}

/// Converts a Nautilus price into the price IB expects for the contract.
///
/// IB takes order prices in the same unit as its market data (the contract's currency times the
/// price magnifier), so the price is multiplied by the magnifier. The product is computed in
/// decimal so a price such as 4.2525 reaches IB as exactly 425.25.
pub(super) fn convert_price(price: Price, magnifier: i32) -> f64 {
    if magnifier <= 1 {
        return price.as_f64();
    }

    convert_decimal(price.as_decimal(), magnifier)
        .unwrap_or_else(|_| price.as_f64() * f64::from(magnifier))
}

/// Converts a price amount, such as a trailing amount, into the amount IB expects.
pub(super) fn convert_decimal(amount: Decimal, magnifier: i32) -> anyhow::Result<f64> {
    let scaled = amount
        .checked_mul(Decimal::from(magnifier.max(1)))
        .ok_or_else(|| anyhow::anyhow!("Price amount {amount} times {magnifier} overflows"))?;
    scaled
        .to_string()
        .parse::<f64>()
        .map_err(|e| anyhow::anyhow!("Failed to convert {scaled} to f64: {e}"))
}

/// Converts a display quantity into the whole units IB expects.
///
/// The conversion is computed in decimal because `Quantity::as_f64` panics above 16 decimal places.
pub(super) fn convert_display_qty(display_qty: Quantity) -> i32 {
    display_qty.as_decimal().to_i32().unwrap_or(i32::MAX)
}

/// Converts an `f64` price amount into the amount IB expects, computing the product in decimal.
pub(super) fn convert_f64(amount: f64, magnifier: i32) -> f64 {
    if magnifier <= 1 {
        return amount;
    }

    Decimal::from_str(&amount.to_string())
        .map_err(anyhow::Error::from)
        .and_then(|amount| convert_decimal(amount, magnifier))
        .unwrap_or_else(|_| amount * f64::from(magnifier))
}

/// Converts a price IB reports for the contract into the Nautilus price, the inverse of
/// [`convert_price`].
pub(super) fn from_ib_price(price: f64, magnifier: i32) -> f64 {
    price / f64::from(magnifier.max(1))
}

fn convert_price_opt(price: Option<Price>, magnifier: i32) -> Option<f64> {
    price.map(|p| convert_price(p, magnifier))
}

pub(super) fn trigger_type_to_ib_trigger_method(
    trigger_type: TriggerType,
) -> ibapi::orders::conditions::TriggerMethod {
    let value = match trigger_type {
        TriggerType::Default => IbTriggerMethod::Default,
        TriggerType::DoubleBidAsk => IbTriggerMethod::DoubleBidAsk,
        TriggerType::LastPrice => IbTriggerMethod::Last,
        TriggerType::DoubleLast => IbTriggerMethod::DoubleLast,
        TriggerType::BidAsk => IbTriggerMethod::BidAsk,
        TriggerType::LastOrBidAsk => IbTriggerMethod::LastOrBidAsk,
        TriggerType::MidPoint => IbTriggerMethod::Midpoint,
        _ => IbTriggerMethod::Default,
    };

    value.ibapi_trigger_method()
}

pub(super) const fn ib_trigger_method_to_trigger_type(
    trigger_method: ibapi::orders::conditions::TriggerMethod,
) -> TriggerType {
    match trigger_method {
        ibapi::orders::conditions::TriggerMethod::Default => TriggerType::Default,
        ibapi::orders::conditions::TriggerMethod::DoubleBidAsk => TriggerType::DoubleBidAsk,
        ibapi::orders::conditions::TriggerMethod::Last => TriggerType::LastPrice,
        ibapi::orders::conditions::TriggerMethod::DoubleLast => TriggerType::DoubleLast,
        ibapi::orders::conditions::TriggerMethod::BidAsk => TriggerType::BidAsk,
        ibapi::orders::conditions::TriggerMethod::LastOrBidAsk => TriggerType::LastOrBidAsk,
        ibapi::orders::conditions::TriggerMethod::Midpoint => TriggerType::MidPoint,
        ibapi::orders::conditions::TriggerMethod::Unknown(_) => TriggerType::Default,
    }
}

#[cfg(test)]
mod tests {
    use ibapi::orders::OrderCondition;
    use nautilus_model::{
        enums::{OrderSide, OrderType, TimeInForce as NautilusTimeInForce, TrailingOffsetType},
        identifiers::{InstrumentId, OrderListId, Symbol as NautilusSymbol, Venue},
        instruments::{
            InstrumentAny,
            stubs::{btcusd_inverse_perp, equity_aapl},
        },
        orders::OrderTestBuilder,
        types::{
            Price, Quantity,
            fixed::{FIXED_PRECISION, check_fixed_precision},
        },
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use ustr::Ustr;

    use super::*;
    use crate::config::InteractiveBrokersInstrumentProviderConfig;

    fn create_quote_quantity_order(
        side: OrderSide,
        order_type: OrderType,
        time_in_force: NautilusTimeInForce,
        tags_json: Option<&str>,
    ) -> (OrderAny, InteractiveBrokersInstrumentProvider) {
        let instrument = btcusd_inverse_perp(1, 0, Price::from("0.5"), Quantity::from("1"));
        let instrument_id = instrument.id;
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        provider.insert_test_instrument(InstrumentAny::CryptoPerpetual(instrument), 4242, 1);

        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(instrument_id)
            .side(side)
            .quantity(Quantity::from("20"))
            .time_in_force(time_in_force)
            .quote_quantity(true);

        if order_type == OrderType::Limit {
            builder.price(Price::from("87306.5"));
        }

        if let Some(tags_json) = tags_json {
            builder.tags(vec![Ustr::from(&format!("IBOrderTags:{tags_json}"))]);
        }

        (builder.build(), provider)
    }

    #[rstest]
    #[case::untagged(None)]
    #[case::tagged_display_size(Some(r#"{"displaySize": 5}"#))]
    fn test_quote_quantity_inverse_market_buy_maps_to_cash_qty(#[case] tags_json: Option<&str>) {
        let (order, provider) = create_quote_quantity_order(
            OrderSide::Buy,
            OrderType::Market,
            NautilusTimeInForce::Gtc,
            tags_json,
        );

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("cash quantity is valid for an inverse MARKET BUY");

        assert_eq!(ib_order.cash_qty, Some(20.0));
        assert_eq!(ib_order.total_quantity, 0.0);
        assert_eq!(ib_order.display_size, IBOrder::default().display_size);
    }

    #[rstest]
    // IB rejects `cashQty` on non-MKT orders with error 10244, so these are denied locally
    #[case::limit(
        OrderSide::Buy,
        OrderType::Limit,
        NautilusTimeInForce::Gtc,
        None,
        "UNSUPPORTED_QUOTE_QUANTITY: Interactive Brokers only accepts a quote quantity (`cash_qty`) for MARKET orders (IB error 10244 for LIMIT sent as LMT); use the base quantity"
    )]
    #[case::market_at_the_close(
        OrderSide::Buy,
        OrderType::Market,
        NautilusTimeInForce::AtTheClose,
        None,
        "UNSUPPORTED_QUOTE_QUANTITY: Interactive Brokers only accepts a quote quantity (`cash_qty`) for MARKET orders (IB error 10244 for MARKET sent as MOC); use the base quantity"
    )]
    #[case::market_tagged_limit(
        OrderSide::Buy,
        OrderType::Market,
        NautilusTimeInForce::Gtc,
        Some(r#"{"orderType":"LMT"}"#),
        "UNSUPPORTED_QUOTE_QUANTITY: Interactive Brokers only accepts a quote quantity (`cash_qty`) for MARKET orders (IB error 10244 for MARKET sent as LMT); use the base quantity"
    )]
    #[case::sell(
        OrderSide::Sell,
        OrderType::Market,
        NautilusTimeInForce::Gtc,
        None,
        "UNSUPPORTED_QUOTE_QUANTITY: Interactive Brokers only accepts a quote quantity (`cash_qty`) for BUY orders; a SELL must use the base quantity"
    )]
    #[case::sell_tagged_buy(
        OrderSide::Sell,
        OrderType::Market,
        NautilusTimeInForce::Gtc,
        Some(r#"{"action":"BUY"}"#),
        "IBOrderTags action BUY conflicts with the SELL order side"
    )]
    #[case::buy_tagged_sell(
        OrderSide::Buy,
        OrderType::Market,
        NautilusTimeInForce::Gtc,
        Some(r#"{"action":"SELL"}"#),
        "IBOrderTags action SELL conflicts with the BUY order side"
    )]
    #[case::tagged_cash_qty(
        OrderSide::Buy,
        OrderType::Market,
        NautilusTimeInForce::Gtc,
        Some(r#"{"cashQty":5.0}"#),
        "IBOrderTags cannot set cash_qty, which the adapter sets from the order"
    )]
    fn test_quote_quantity_order_is_denied_before_submission(
        #[case] side: OrderSide,
        #[case] order_type: OrderType,
        #[case] time_in_force: NautilusTimeInForce,
        #[case] tags_json: Option<&str>,
        #[case] expected: &str,
    ) {
        let (order, provider) =
            create_quote_quantity_order(side, order_type, time_in_force, tags_json);

        let err = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect_err("the quote quantity order must be denied");

        let message = format!("{err:#}");
        assert_eq!(message, expected);
    }

    #[rstest]
    fn test_quote_quantity_without_inverse_instrument_is_rejected() {
        let instrument_id = InstrumentId::new(NautilusSymbol::from("AAPL"), Venue::from("NASDAQ"));
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1000"))
            .quote_quantity(true)
            .build();

        let err = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect_err("quote quantity needs an inverse instrument");

        assert_eq!(
            format!("{err:#}"),
            "UNSUPPORTED_QUOTE_QUANTITY: Interactive Brokers only accepts a quote quantity (`cash_qty`) for inverse instruments; AAPL.NASDAQ must use the base quantity"
        );
    }

    #[rstest]
    #[case::sell_short(OrderSide::Sell, r#"{"action":"SSHORT"}"#, Action::SellShort)]
    #[case::sell_long(OrderSide::Sell, r#"{"action":"SLONG"}"#, Action::SellLong)]
    #[case::same_side(OrderSide::Buy, r#"{"action":"BUY"}"#, Action::Buy)]
    fn test_tagged_action_within_order_side_is_applied(
        #[case] side: OrderSide,
        #[case] tags_json: &str,
        #[case] expected: Action,
    ) {
        let order = create_test_order_with_side_and_tags(side, tags_json);
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("an action within the order side is valid");

        assert_eq!(ib_order.action, expected);
    }

    #[rstest]
    #[case::sell_tagged_buy(
        OrderSide::Sell,
        r#"{"action":"BUY"}"#,
        "IBOrderTags action BUY conflicts with the SELL order side"
    )]
    #[case::buy_tagged_sell_short(
        OrderSide::Buy,
        r#"{"action":"SSHORT"}"#,
        "IBOrderTags action SSHORT conflicts with the BUY order side"
    )]
    #[case::order_id(OrderSide::Buy, r#"{"orderId":99}"#, "IBOrderTags cannot set order_id")]
    #[case::client_id(
        OrderSide::Buy,
        r#"{"clientId":7}"#,
        "IBOrderTags cannot set client_id"
    )]
    #[case::perm_id(
        OrderSide::Buy,
        r#"{"permId":12345}"#,
        "IBOrderTags cannot set perm_id"
    )]
    #[case::order_ref(
        OrderSide::Buy,
        r#"{"orderRef":"OTHER"}"#,
        "IBOrderTags cannot set order_ref"
    )]
    #[case::total_quantity(
        OrderSide::Buy,
        r#"{"totalQuantity":500}"#,
        "IBOrderTags cannot set total_quantity"
    )]
    #[case::parent_id(
        OrderSide::Buy,
        r#"{"parentId":3}"#,
        "IBOrderTags cannot set parent_id"
    )]
    #[case::transmit(
        OrderSide::Buy,
        r#"{"transmit":false}"#,
        "IBOrderTags cannot set transmit"
    )]
    fn test_tags_that_break_order_tracking_are_rejected(
        #[case] side: OrderSide,
        #[case] tags_json: &str,
        #[case] expected: &str,
    ) {
        let order = create_test_order_with_side_and_tags(side, tags_json);
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let err = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect_err("the tag must be rejected");

        let message = format!("{err:#}");
        assert!(message.contains(expected), "unexpected reason: {message}");
    }

    fn create_test_order_with_side_and_tags(side: OrderSide, tags_json: &str) -> OrderAny {
        let instrument_id = InstrumentId::new(NautilusSymbol::from("AAPL"), Venue::from("NASDAQ"));

        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .side(side)
            .quantity(Quantity::from(100))
            .price(Price::from("150.00"))
            .tags(vec![Ustr::from(&format!("IBOrderTags:{tags_json}"))])
            .build()
    }

    fn create_test_order_with_tags(tags_json: &str) -> OrderAny {
        let instrument_id = InstrumentId::new(NautilusSymbol::from("AAPL"), Venue::from("NASDAQ"));

        let tag = Ustr::from(&format!("IBOrderTags:{tags_json}"));
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100))
            .price(Price::from("150.00"))
            .tags(vec![tag])
            .build()
    }

    #[rstest]
    fn test_active_start_time_encoding() {
        let tags_json = r#"{"activeStartTime": "20250101 09:30:00 UTC"}"#;
        let order = create_test_order_with_tags(tags_json);
        let config = InteractiveBrokersInstrumentProviderConfig::default();
        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();

        let result = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001");
        assert!(result.is_ok());
        let ib_order = result.unwrap();

        assert_eq!(ib_order.active_start_time, "20250101 09:30:00 UTC");
    }

    #[rstest]
    fn test_active_stop_time_encoding() {
        let tags_json = r#"{"activeStopTime": "20250101 16:00:00 UTC"}"#;
        let order = create_test_order_with_tags(tags_json);
        let config = InteractiveBrokersInstrumentProviderConfig::default();
        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();

        let result = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001");
        assert!(result.is_ok());
        let ib_order = result.unwrap();

        assert_eq!(ib_order.active_stop_time, "20250101 16:00:00 UTC");
    }

    #[rstest]
    fn test_both_active_times_encoding() {
        let tags_json = r#"{"activeStartTime": "20250101 09:30:00 UTC", "activeStopTime": "20250101 16:00:00 UTC"}"#;
        let order = create_test_order_with_tags(tags_json);
        let config = InteractiveBrokersInstrumentProviderConfig::default();
        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();

        let result = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001");
        assert!(result.is_ok());
        let ib_order = result.unwrap();

        assert_eq!(ib_order.active_start_time, "20250101 09:30:00 UTC");
        assert_eq!(ib_order.active_stop_time, "20250101 16:00:00 UTC");
    }

    #[rstest]
    fn test_at_the_open_maps_to_ib_opg() {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100))
            .time_in_force(NautilusTimeInForce::AtTheOpen)
            .build();

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.tif, TimeInForce::OnOpen);
    }

    #[rstest]
    fn test_tags_apply_market_on_open_alias() {
        let tags_json = r#"{"orderType":"MarketOnOpen"}"#;
        let order = create_test_order_with_tags(tags_json);

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.order_type, "MKT");
        assert_eq!(ib_order.tif, TimeInForce::OnOpen);
    }

    #[rstest]
    #[case::gtd(r#"{"timeInForce":"GTD"}"#, TimeInForce::GoodTillDate)]
    #[case::lowercase(r#"{"tif":"ioc"}"#, TimeInForce::ImmediateOrCancel)]
    #[case::snake_key(r#"{"time_in_force":"DTC"}"#, TimeInForce::DayTillCanceled)]
    fn test_tags_apply_time_in_force(#[case] tags_json: &str, #[case] expected: TimeInForce) {
        let order = create_test_order_with_tags(tags_json);

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.tif, expected);
    }

    #[rstest]
    fn test_tags_apply_at_auction_alias() {
        let tags_json = r#"{"orderType":"AtAuction","limitPrice":150.0}"#;
        let order = create_test_order_with_tags(tags_json);

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.order_type, "MTL");
        assert_eq!(ib_order.tif, TimeInForce::Auction);
        assert_eq!(ib_order.limit_price, Some(150.0));
    }

    #[rstest]
    fn test_tags_apply_auction_limit_fields() {
        let tags_json = r#"{
            "orderType": "AuctionLimit",
            "startingPrice": 1.25,
            "stockRefPrice": 150.25,
            "delta": 0.5,
            "stockRangeLower": 145.0,
            "stockRangeUpper": 155.0
        }"#;
        let order = create_test_order_with_tags(tags_json);

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.order_type, "LMT");
        assert_eq!(ib_order.starting_price, Some(1.25));
        assert_eq!(ib_order.stock_ref_price, Some(150.25));
        assert_eq!(ib_order.delta, Some(0.5));
        assert_eq!(ib_order.stock_range_lower, Some(145.0));
        assert_eq!(ib_order.stock_range_upper, Some(155.0));
    }

    #[rstest]
    fn test_tags_apply_auction_relative_fields() {
        let tags_json = r#"{"orderType":"AuctionRelative","auxPrice":0.01}"#;
        let order = create_test_order_with_tags(tags_json);

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.order_type, "REL");
        assert_eq!(ib_order.aux_price, Some(0.01));
    }

    #[rstest]
    fn test_tags_apply_generic_ib_order_fields() {
        let tags_json = r#"{
            "displaySize": 25,
            "triggerMethod": 2,
            "overridePercentageConstraints": true,
            "rule80A": "A",
            "openClose": "O",
            "origin": 1,
            "shortSaleSlot": 2,
            "designatedLocation": "SLB",
            "discretionaryAmt": 0.12,
            "optOutSmartRouting": true,
            "volatility": 23.5,
            "volatilityType": 2,
            "continuousUpdate": true,
            "referencePriceType": 2,
            "deltaNeutralOrderType": "MKT",
            "deltaNeutralAuxPrice": 1.25,
            "scaleInitLevelSize": 10,
            "scaleAutoReset": true,
            "hedgeType": "D",
            "hedgeParam": "0.5",
            "algoStrategy": "Adaptive",
            "algoParams": [{"tag": "adaptivePriority", "value": "Normal"}],
            "notHeld": true,
            "mifid2DecisionMaker": "maker",
            "autoCancelParent": true,
            "minTradeQty": 5,
            "competeAgainstBestOffset": 0.01,
            "midOffsetAtWhole": 0.02,
            "referenceContractId": 123,
            "referenceExchange": "SMART",
            "adjustedOrderType": "STP",
            "triggerPrice": 149.0,
            "conditionsIgnoreRth": true,
            "usePriceMgmtAlgo": true,
            "duration": 30,
            "postToAts": 10,
            "includeOvernight": true,
            "manualOrderIndicator": 1,
            "submitter": "SUB",
            "NonGuaranteed": true,
            "orderComboLegs": [{"price": 1.23}],
            "softDollarTier": {"name": "tier", "value": "val", "display_name": "display"}
        }"#;
        let order = create_test_order_with_tags(tags_json);

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.display_size, Some(25));
        assert_eq!(
            ib_order.trigger_method,
            ibapi::orders::conditions::TriggerMethod::Last
        );
        assert!(ib_order.override_percentage_constraints);
        assert_eq!(ib_order.rule_80_a, Some(ibapi::orders::Rule80A::Agency));
        assert_eq!(
            ib_order.open_close,
            Some(ibapi::orders::OrderOpenClose::Open)
        );
        assert_eq!(ib_order.origin, ibapi::orders::OrderOrigin::Firm);
        assert_eq!(
            ib_order.short_sale_slot,
            ibapi::orders::ShortSaleSlot::ThirdParty
        );
        assert_eq!(ib_order.designated_location, "SLB");
        assert_eq!(ib_order.discretionary_amt, 0.12);
        assert!(ib_order.opt_out_smart_routing);
        assert_eq!(ib_order.volatility, Some(23.5));
        assert_eq!(
            ib_order.volatility_type,
            Some(ibapi::orders::VolatilityType::Annual)
        );
        assert!(ib_order.continuous_update);
        assert_eq!(
            ib_order.reference_price_type,
            Some(ibapi::orders::ReferencePriceType::NBBO)
        );
        assert_eq!(ib_order.delta_neutral_order_type, "MKT");
        assert_eq!(ib_order.delta_neutral_aux_price, Some(1.25));
        assert_eq!(ib_order.scale_init_level_size, Some(10));
        assert!(ib_order.scale_auto_reset);
        assert_eq!(ib_order.hedge_type, "D");
        assert_eq!(ib_order.hedge_param, "0.5");
        assert_eq!(ib_order.algo_strategy, "Adaptive");
        assert_eq!(ib_order.algo_params[0].tag, "adaptivePriority");
        assert_eq!(ib_order.algo_params[0].value, "Normal");
        assert!(ib_order.not_held);
        assert_eq!(ib_order.mifid2_decision_maker, "maker");
        assert!(ib_order.auto_cancel_parent);
        assert_eq!(ib_order.min_trade_qty, Some(5));
        assert_eq!(ib_order.compete_against_best_offset, Some(0.01));
        assert_eq!(ib_order.mid_offset_at_whole, Some(0.02));
        assert_eq!(ib_order.reference_contract_id, 123);
        assert_eq!(ib_order.reference_exchange, "SMART");
        assert_eq!(ib_order.adjusted_order_type, "STP");
        assert_eq!(ib_order.trigger_price, Some(149.0));
        assert!(ib_order.conditions_ignore_rth);
        assert!(ib_order.use_price_mgmt_algo);
        assert_eq!(ib_order.duration, Some(30));
        assert_eq!(ib_order.post_to_ats, Some(10));
        assert!(ib_order.include_overnight);
        assert_eq!(ib_order.manual_order_indicator, Some(1));
        assert_eq!(ib_order.submitter, "SUB");
        assert_eq!(ib_order.order_combo_legs[0].price, Some(1.23));
        assert_eq!(ib_order.soft_dollar_tier.name, "tier");
        assert_eq!(ib_order.soft_dollar_tier.value, "val");
        assert_eq!(ib_order.soft_dollar_tier.display_name, "display");
        assert!(
            ib_order
                .smart_combo_routing_params
                .iter()
                .any(|tag| tag.tag == "NonGuaranteed" && tag.value == "1")
        );
    }

    #[rstest]
    fn test_invalid_tag_set_rejects_order_transform() {
        let tags_json = r#"{"whatIf": true, "displaySize": "invalid"}"#;
        let order = create_test_order_with_tags(tags_json);

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let result = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001");

        assert!(result.is_err());
        assert!(
            result
                .expect_err("invalid tag set should reject the order")
                .to_string()
                .contains("Invalid IBOrderTags field display_size")
        );
    }

    #[rstest]
    fn test_non_utc_datetime_tag_rejects_order_transform() {
        let tags_json = r#"{"activeStartTime": "20250101 09:30:00 EST"}"#;
        let order = create_test_order_with_tags(tags_json);

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let result = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001");

        assert!(result.is_err());
        assert!(
            result
                .expect_err("non-UTC datetime tag should reject the order")
                .to_string()
                .contains("Invalid IBOrderTags field active_start_time")
        );
    }

    #[rstest]
    #[case::below_quantity("50", "{}", Some(40))]
    #[case::equal_to_quantity("40.5", "{}", IBOrder::default().display_size)]
    #[case::above_quantity("40.2", "{}", IBOrder::default().display_size)]
    #[case::tag_below_quantity("30", r#"{"displaySize": 25}"#, Some(25))]
    #[case::tag_above_quantity("20", r#"{"displaySize": 25}"#, IBOrder::default().display_size)]
    fn test_display_size_set_only_below_quantity(
        #[case] quantity: &str,
        #[case] tags_json: &str,
        #[case] expected: Option<i32>,
    ) {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100))
            .price(Price::from("150.00"))
            .display_qty(Quantity::from("40.5"))
            .tags(vec![Ustr::from(&format!("IBOrderTags:{tags_json}"))])
            .build();
        order.set_quantity(Quantity::from(quantity));

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.total_quantity, quantity.parse::<f64>().unwrap());
        assert_eq!(ib_order.display_size, expected);
    }

    #[rstest]
    #[case::shows_full_quantity("40", IBOrder::default().display_size)]
    #[case::hides_quantity("100", Some(40))]
    fn test_display_size_accepts_maximum_display_qty_precision(
        #[case] quantity: &str,
        #[case] expected: Option<i32>,
    ) {
        // `defi` builds accept 18 decimal places, which `Quantity::as_f64` rejects
        let precision = if check_fixed_precision(18).is_ok() {
            18
        } else {
            FIXED_PRECISION
        };

        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(quantity))
            .price(Price::from("150.00"))
            .display_qty(Quantity::from_decimal_dp(dec!(40), precision).unwrap())
            .build();

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.display_size, expected);
        assert_eq!(requested_display_size(&order).unwrap(), Some(40));
    }

    #[rstest]
    fn test_gtd_orders_encode_ib_timestamp_string() {
        let expire_time = UnixNanos::from(
            "2025-01-15T14:30:00Z"
                .parse::<jiff::Timestamp>()
                .expect("valid datetime"),
        );
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100))
            .price(Price::from("150.00"))
            .time_in_force(NautilusTimeInForce::Gtd)
            .expire_time(expire_time)
            .build();

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.tif, TimeInForce::GoodTillDate);
        assert_eq!(ib_order.good_till_date, "20250115 14:30:00 UTC");
    }

    #[rstest]
    fn test_trailing_stop_market_uses_aux_price_not_trailing_percent() {
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(100))
            .trigger_price(Price::from("149.50"))
            .trailing_offset(dec!(0.5))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build();

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.aux_price, Some(0.5));
        assert_eq!(ib_order.trail_stop_price, Some(149.5));
        assert_eq!(ib_order.trailing_percent, None);
    }

    #[rstest]
    fn test_trailing_stop_market_uses_trailing_percent_for_basis_points() {
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(100))
            .trigger_price(Price::from("149.50"))
            .trailing_offset(dec!(25))
            .trailing_offset_type(TrailingOffsetType::BasisPoints)
            .build();

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.aux_price, None);
        assert_eq!(ib_order.trailing_percent, Some(0.25));
        assert_eq!(ib_order.trail_stop_price, Some(149.5));
    }

    #[rstest]
    fn test_trailing_stop_market_rejects_unsupported_trailing_offset_type() {
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(100))
            .trigger_price(Price::from("149.50"))
            .trailing_offset(dec!(5))
            .trailing_offset_type(TrailingOffsetType::Ticks)
            .build();

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let err = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect_err("unsupported trailing offset type should fail");

        assert_eq!(
            err.to_string(),
            "`TrailingOffsetType` Ticks is not supported"
        );
    }

    #[rstest]
    fn test_tags_apply_conditions_and_cancel_order_policy() {
        let tags_json = r#"{
            "outsideRth": true,
            "whatIf": true,
            "conditionsCancelOrder": true,
            "conditions": [
                {
                    "type": "price",
                    "conId": 265598,
                    "exchange": "SMART",
                    "price": 150.0,
                    "isMore": true,
                    "triggerMethod": 2,
                    "conjunction": "and"
                },
                {
                    "type": "time",
                    "time": "20251230 14:30:00 US/Eastern",
                    "isMore": false,
                    "conjunction": "or"
                }
            ]
        }"#;
        let order = create_test_order_with_tags(tags_json);

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert!(ib_order.outside_rth);
        assert!(ib_order.what_if);
        assert!(ib_order.conditions_cancel_order);
        assert_eq!(ib_order.conditions.len(), 2);

        match &ib_order.conditions[0] {
            OrderCondition::Price(condition) => {
                assert_eq!(condition.contract_id, 265_598);
                assert_eq!(condition.exchange, "SMART");
                assert_eq!(condition.price, 150.0);
                assert!(condition.is_more);
                assert!(condition.is_conjunction);
            }
            other => panic!("unexpected first condition: {other:?}"),
        }

        match &ib_order.conditions[1] {
            OrderCondition::Time(condition) => {
                assert_eq!(condition.time, "20251230 14:30:00 US/Eastern");
                assert!(!condition.is_more);
                assert!(!condition.is_conjunction);
            }
            other => panic!("unexpected second condition: {other:?}"),
        }
    }

    #[rstest]
    fn test_order_list_id_does_not_set_oca_group() {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100))
            .price(Price::from("150.00"))
            .order_list_id(OrderListId::from("OL-001"))
            .build();

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert!(ib_order.oca_group.is_empty());
    }

    #[rstest]
    fn test_explicit_oca_group_tag_overrides_order_list_default() {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100))
            .price(Price::from("150.00"))
            .order_list_id(OrderListId::from("OL-001"))
            .tags(vec![Ustr::from(
                r#"IBOrderTags:{"ocaGroup":"CUSTOM-GROUP","ocaType":1}"#,
            )])
            .build();

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.oca_group, "CUSTOM-GROUP");
        assert_eq!(ib_order.oca_type, ibapi::orders::OcaType::from(1));
    }

    fn magnified_provider(price_magnifier: i32) -> InteractiveBrokersInstrumentProvider {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        provider.insert_test_instrument(
            InstrumentAny::Equity(equity_aapl()),
            4242,
            price_magnifier,
        );
        provider
    }

    #[rstest]
    #[case::magnified(100, "4.2525", 425.25)]
    #[case::on_grid(100, "4.8625", 486.25)]
    #[case::unmagnified(1, "4.2525", 4.2525)]
    fn test_convert_price_multiplies_by_magnifier_exactly(
        #[case] magnifier: i32,
        #[case] price: &str,
        #[case] expected: f64,
    ) {
        assert_eq!(convert_price(Price::from(price), magnifier), expected);
    }

    #[rstest]
    fn test_convert_price_avoids_binary_float_product_error() {
        // The float product of 4.2525 and 100 is 425.25000000000006
        assert_ne!(4.2525_f64 * 100.0, 425.25);
        assert_eq!(convert_price(Price::from("4.2525"), 100), 425.25);
    }

    #[rstest]
    fn test_convert_decimal_returns_error_on_overflow() {
        assert!(convert_decimal(Decimal::MAX, 100).is_err());
        assert!(convert_decimal(Decimal::MAX, 1).is_ok());
    }

    #[rstest]
    fn test_from_ib_price_divides_by_magnifier() {
        assert_eq!(from_ib_price(425.25, 100), 4.2525);
        assert_eq!(from_ib_price(425.25, 1), 425.25);
        assert_eq!(from_ib_price(425.25, 0), 425.25);
    }

    #[rstest]
    fn test_magnified_limit_order_sends_ib_unit_price() {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("AAPL.XNAS"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(1))
            .price(Price::from("4.2525"))
            .build();

        let ib_order = nautilus_order_to_ib_order(&order, &magnified_provider(100), 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.limit_price, Some(425.25));
    }

    #[rstest]
    fn test_magnified_stop_limit_order_sends_ib_unit_prices() {
        let order = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(InstrumentId::from("AAPL.XNAS"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .price(Price::from("4.2525"))
            .trigger_price(Price::from("4.3025"))
            .build();

        let ib_order = nautilus_order_to_ib_order(&order, &magnified_provider(100), 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.limit_price, Some(425.25));
        assert_eq!(ib_order.aux_price, Some(430.25));
    }

    #[rstest]
    #[case::price_amount(TrailingOffsetType::Price, dec!(0.0525), Some(5.25), None)]
    #[case::basis_points(TrailingOffsetType::BasisPoints, dec!(50), None, Some(0.5))]
    fn test_magnified_trailing_stop_scales_price_amounts_only(
        #[case] offset_type: TrailingOffsetType,
        #[case] offset: rust_decimal::Decimal,
        #[case] expected_aux: Option<f64>,
        #[case] expected_percent: Option<f64>,
    ) {
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(InstrumentId::from("AAPL.XNAS"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .trigger_price(Price::from("4.8125"))
            .trailing_offset(offset)
            .trailing_offset_type(offset_type)
            .build();

        let ib_order = nautilus_order_to_ib_order(&order, &magnified_provider(100), 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.aux_price, expected_aux);
        assert_eq!(ib_order.trailing_percent, expected_percent);
        assert_eq!(ib_order.trail_stop_price, Some(481.25));
    }

    #[rstest]
    fn test_ib_bar_close_round_trips_through_a_limit_order() {
        let provider = magnified_provider(100);
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let prices = crate::data::convert::IbPriceConverter::new(4)
            .with_price_magnifier(provider.get_price_magnifier(&instrument_id));

        // IB reports the bar and takes the order in the same unit
        let bar_close = prices.price(425.25).unwrap();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(1))
            .price(bar_close)
            .build();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(bar_close, Price::from("4.2525"));
        assert_eq!(ib_order.limit_price, Some(425.25));
    }
}
